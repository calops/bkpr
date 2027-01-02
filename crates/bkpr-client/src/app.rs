use crate::appearance::Region;
use crate::graphical_view;
use crate::harness_hint;
use crate::metadata::ProjectSpan;
use crate::modal_form;
use crate::themes::ThemeId;
use crate::transport::{Endpoint, RegisteredClient};
use crate::tree::{Node as TreeNode, Owner as TreeOwner, Target as TreeTarget, Tree};
use crate::{
    controller::*,
    transport,
    updates::{self, InputPump, Pump, Snapshot},
};
use anyhow::{Context, Result, bail};
use bkpr_protocol::*;
use bkpr_tui_framework::button::{Choice, ChoiceLabels, ChoiceRow};
use bkpr_tui_framework::overlay::{
    OverlayStack, Placement as OverlayPlacement, PointerPhase, PointerRoute,
    Policy as OverlayPolicy,
};
use bkpr_tui_framework::{ClientEvent, *};
use bkpr_unix::{PollFd, PollFlags, PollSet, poll};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    io::{Read, Write},
    os::fd::{AsFd, BorrowedFd},
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use termwiz::input::{InputEvent, InputParser, Modifiers, MouseButtons};

/// Keep a quarter of each shared scene resource budget available for non-pane
/// frames before optional pane chrome claims slots.
const NON_PANE_SCENE_IMAGE_RESERVE: usize = bkpr_tui_framework::MAX_SCENE_IMAGES / 4;
const NON_PANE_SCENE_PLACEMENT_RESERVE: usize = bkpr_tui_framework::MAX_SCENE_PLACEMENTS / 4;
const PANE_PLACEMENT_BASE: u32 = 0x10000;

fn sidebar_popup_target<'a>(
    tree: &'a Tree,
    app: &App,
    consent_open: bool,
) -> Option<&'a TreeTarget> {
    crate::controller::tree_popup_target(
        tree,
        consent_open
            || app.state.form.is_some()
            || app.state.prefix
            || app.picker_open()
            || app.sidebar_menu.is_some()
            || app.search_open()
            || app.usage.focused,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_tree_chrome(
    surface: &mut UiSurface,
    theme: &Theme,
    size: Size,
    state: &Controller,
    rects: &[(String, Rect)],
    pane_graphics: &[Rect],
    guide_rows: u16,
    hovered_pane: Option<&str>,
    tree: &Tree,
    active_owner: TreeOwner,
    popup: Option<(&TreeTarget, ColorSource)>,
    palette: &crate::project_colors::ProjectPalette,
    projects: &mut Vec<ProjectSpan>,
    working_titles: &mut Vec<ProjectSpan>,
    foregrounds: &mut Vec<ForegroundSpan>,
    guide_projection: &mut GuideProjection,
) -> Vec<(TreeTarget, u16)> {
    let context = || TreeChromeContext {
        native: ChromeContext {
            size,
            state,
            rects,
            pane_graphics,
            guide_rows,
            hovered_pane,
        },
        tree,
        active: active_owner,
        popup,
    };
    let hits = tree_chrome(surface, context(), projects, working_titles);
    theme_tree_chrome(
        surface,
        theme,
        context(),
        palette,
        projects,
        (foregrounds, guide_projection),
    );
    hits
}

fn material_caption(frame: &Frame, rect: Rect, bottom: bool) -> Rect {
    let y = rect.y
        + if bottom {
            rect.height.saturating_sub(1)
        } else {
            0
        };
    let width = if rect.width >= 3 && usize::from(y) < frame.rows.len() {
        frame.rows[usize::from(y)].cells
            [usize::from(rect.x + 1)..usize::from(rect.x + rect.width - 1)]
            .iter()
            .rposition(|cell| !matches!(cell.text.as_str(), " " | "─"))
            .map_or(0, |index| index as u16 + 1)
    } else {
        0
    };
    Rect {
        x: rect.x + 1,
        y,
        width,
        height: 1,
    }
}

fn material_border(frame: &mut Frame, rect: Rect, visible: bool, captions: &[Rect]) {
    if rect.width < 3 || rect.height < 3 {
        return;
    }
    let right = rect.x + rect.width - 1;
    let bottom = rect.y + rect.height - 1;
    let mut paint = |x: u16, y: u16, glyph: &str| {
        if captions
            .iter()
            .any(|caption| caption.y == y && x >= caption.x && x < caption.x + caption.width)
        {
            return;
        }
        let cell = &mut frame.rows[usize::from(y)].cells[usize::from(x)];
        cell.text.clear();
        cell.width = 1;
        cell.hyperlink = None;
        cell.text.push_str(if visible { glyph } else { " " });
    };
    for x in rect.x..=right {
        paint(
            x,
            rect.y,
            if x == rect.x {
                "╭"
            } else if x == right {
                "╮"
            } else {
                "─"
            },
        );
        paint(
            x,
            bottom,
            if x == rect.x {
                "╰"
            } else if x == right {
                "╯"
            } else {
                "─"
            },
        );
    }
    for y in rect.y + 1..bottom {
        paint(rect.x, y, "│");
        paint(right, y, "│");
    }
}

fn raised_material(
    graphics: &crate::chrome_graphics::ChromeGraphics,
    frame: &mut Frame,
    effects: &mut Frame,
    outer: Rect,
    base: u32,
    top_control: Option<Rect>,
) -> bool {
    let local = Rect {
        x: 0,
        y: 0,
        width: frame.size.cols,
        height: frame.size.rows,
    };
    let mut captions = [
        material_caption(frame, local, false),
        material_caption(frame, local, true),
    ];
    if let Some(control) = top_control {
        captions[0].width = captions[0]
            .width
            .max((control.x + control.width).saturating_sub(captions[0].x));
    }
    let body = window::content(frame.size);
    let exclusions = [body, captions[0], captions[1]].map(|rect| Rect {
        x: outer.x + rect.x,
        y: outer.y + rect.y,
        ..rect
    });
    let ready = local.width >= 3
        && local.height >= 3
        && graphics.decorate_window_in_clipped(effects, outer, true, base, &exclusions);
    material_border(frame, local, !ready, &captions);
    ready
}

fn button_graphics<'a>(id: &'static str, rect: Rect, frame: &'a Frame, faint: bool) -> Surface<'a> {
    Surface {
        palette: None,
        id,
        content: SurfaceContent::Graphics,
        rect,
        frame,
        selection: &[],
        search: &[],
        focused: false,
        faint,
    }
}

const SIDEBAR_MENU: &str = "ui:sidebar-menu";
const CHAT_CELLS: &str = "ui:chat";

struct SidebarMenu {
    target: TreeTarget,
    widget: bkpr_tui_framework::context_menu::ContextMenu<crate::keyguide::Action>,
}

#[path = "chat.rs"]
mod chat;
#[path = "chat_controls.rs"]
mod chat_controls;
#[path = "chat_draft.rs"]
mod chat_draft;
#[path = "chat_images.rs"]
mod chat_images;
#[path = "composer_drop.rs"]
mod composer_drop;
#[path = "composer_files.rs"]
mod composer_files;
#[path = "composer_paste.rs"]
mod composer_paste;
#[path = "diagnostics.rs"]
mod diagnostics;
#[path = "graphical_input.rs"]
mod graphical_input;
#[path = "graphical_ui.rs"]
mod graphical_ui;
#[path = "identity_copy.rs"]
mod identity_copy;
#[path = "inline_widget.rs"]
mod inline_widget;
#[path = "jobs.rs"]
mod jobs;
#[path = "management.rs"]
mod management;
#[path = "pane_feedback.rs"]
mod pane_feedback;
#[path = "pane_scene.rs"]
mod pane_scene;
#[path = "recovery_picker.rs"]
mod recovery_picker;
#[path = "recovery_ui.rs"]
mod recovery_ui;
#[path = "resizing.rs"]
mod resizing;
#[path = "roles_ui.rs"]
mod roles_ui;
#[path = "scrollback.rs"]
mod scrollback;
#[path = "search.rs"]
mod search;
#[path = "selection.rs"]
mod selection;
#[path = "sessions.rs"]
mod sessions;
#[path = "theme_switcher.rs"]
mod theme_switcher;
use sessions::{Coordinator, SessionAction};

enum Background {
    Management(management::Completion),
    DisplayControl(Box<graphical_ui::Completion>),
    Resize(management::Completion),
    SessionStop(Result<()>),
    Recovery(Box<recovery_ui::Completion>),
    Chat(Box<Result<chat::Completion>>),
    ComposerPaste(Vec<composer_files::DraftFile>),
    ComposerPastePaths(Arc<[(PathBuf, String)]>),
    Role(bkpr_protocol::roles::RoleResponse),
    WidgetPrograms(inline_widget::Support),
    WidgetReport,
    CiRefresh {
        owner: TreeOwner,
        target: bkpr_protocol::CiRefreshTarget,
        result: Result<()>,
    },
    Attached {
        pane: String,
        attached: Box<Attached>,
    },
}
struct ManagementIntent {
    epoch: u64,
    selection: Option<management::Selection>,
    created_directory: Option<PathBuf>,
    /// Window presented when this client asked to close something.
    closing_in: Option<(String, Option<String>)>,
    /// Message to reveal once a reopened chat pane is selected.
    jump: Option<chat::Jump>,
}
enum CompletionPlan {
    Cancel,
    Remote,
    Local { query: String, base: PathBuf },
}
const RECENT_DIRECTORY_LIMIT: usize = 12;
enum RetirementPolicy {
    Visible,
    Waiting(updates::Receipt),
    Revoked,
    Failed,
}
struct RetiringCandidate {
    pane: String,
    attached: Attached,
}
struct PointerOrigin {
    pane: String,
    view: String,
}
#[derive(Clone)]
enum PointerCapture {
    Ui,
    Resize,
    SidebarResize { size: Size, offset: i32 },
    Pane(Arc<PointerOrigin>),
    Graphical,
    Selection(Arc<PointerOrigin>),
    ChatSelection,
    ChatDivider,
    ChatQuestion,
}
struct PressedPointer {
    origin: Arc<PointerOrigin>,
    event: MouseEvent,
    admitted: bool,
    release: Option<Operation>,
}
impl PressedPointer {
    fn release_operation(&self) -> Operation {
        let mut event = self.event;
        event.action = MouseAction::Release;
        Operation::Pane {
            pane_id: self.origin.pane.clone(),
            request: PaneRequest::Mouse {
                view_id: self.origin.view.clone(),
                event,
            },
        }
    }
}

/// Physical-client input, takeover and clipboard-consent preferences.
#[derive(Clone)]
pub struct Options {
    /// Disable pane input and management mutations without changing sizing eligibility.
    pub read_only: bool,
    /// Request takeover when each session attachment activates.
    pub detach_others: bool,
    /// Clipboard policy: `"ask"` prompts for unsolicited reads, `"allow"` skips those prompts,
    /// and `"deny"` blocks clipboard exchange. Host terminal permissions still apply.
    pub clipboard_policy: String,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            read_only: false,
            detach_others: false,
            clipboard_policy: "ask".into(),
        }
    }
}

struct ViewFailure {
    summary: String,
    diagnostic: diagnostics::DiagnosticId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestorePhase {
    /// Normal attached view whose snapshots are live.
    Active,
    /// Hidden sibling suspended by client-local zoom.
    Suspended,
    /// Waiting for a snapshot of the provisional restore policy.
    CheckpointPending,
    /// Provisional restore policy observed; ready for final policy.
    CheckpointObserved,
    /// Waiting for a snapshot of the final restored policy.
    FinalPending,
}

fn same_view_spec(left: &ViewSpec, right: &ViewSpec) -> bool {
    left.size == right.size
        && left.interactive == right.interactive
        && left.visible == right.visible
        && left.input == right.input
        && left.clipboard == right.clipboard
        && left.kitty_graphics == right.kitty_graphics
}

struct Attached {
    view: String,
    spec: ViewSpec,
    pump: Pump<Snapshot>,
    metadata: PaneSnapshot,
    clipboard_id: Option<String>,
    frame: Option<Frame>,
    history: bool,
    revision: u64,
    images: pane_scene::ViewImages,
    /// Prepared terminal payloads for newly received images, awaiting the writer.
    transports: Vec<bkpr_tui_framework::PreparedTransport>,
    queued_colors: Option<(u64, ThemeId, u64)>,
    retirement_requested: bool,
    restore: RestorePhase,
    retirement_policy: RetirementPolicy,
    retirement_focus_out: bool,
    retirement_error: Option<anyhow::Error>,
}
impl Attached {
    /// Metadata from a fresh active projection; suspended/restoring views use registry facts.
    fn live_metadata(&self) -> Option<&PaneSnapshot> {
        (self.restore == RestorePhase::Active).then_some(&self.metadata)
    }

    /// Apply a polled snapshot while fencing clipboard authority and metadata across
    /// suspension and the two-step restore checkpoint.
    fn apply_snapshot(&mut self, mut snapshot: updates::Snapshot) -> Result<()> {
        let matched = snapshot
            .metadata
            .views
            .iter()
            .any(|info| info.id == self.view && same_view_spec(&info.spec, &self.spec));
        let allow_clipboard = match self.restore {
            RestorePhase::Active => self.spec.clipboard,
            RestorePhase::FinalPending => matched && self.spec.clipboard,
            RestorePhase::Suspended
            | RestorePhase::CheckpointPending
            | RestorePhase::CheckpointObserved => false,
        };
        if !allow_clipboard {
            snapshot.metadata.clipboard = None;
        }
        let phase = self.restore;
        self.apply(snapshot)?;
        if !allow_clipboard {
            self.metadata.clipboard = None;
            self.clipboard_id = None;
        }
        match (phase, matched) {
            (RestorePhase::CheckpointPending, true) => {
                self.restore = RestorePhase::CheckpointObserved;
            }
            (RestorePhase::FinalPending, true) => {
                self.restore = RestorePhase::Active;
            }
            _ => {}
        }
        Ok(())
    }

    fn retire(
        &mut self,
        input: &InputPump,
        pane: &str,
        focus_out: bool,
        wait_policy: bool,
        drain_ready: bool,
    ) -> Result<Option<updates::Receipt>> {
        self.retirement_requested = true;
        self.pump.cancel();
        self.retirement_focus_out |= focus_out;
        if matches!(self.retirement_policy, RetirementPolicy::Visible) {
            let mut hidden = self.spec.clone();
            hidden.visible = false;
            hidden.interactive = false;
            hidden.clipboard = false;
            // Previously accepted input still drains under its original grant.
            self.retirement_policy =
                RetirementPolicy::Waiting(input.policy(pane, &self.view, hidden)?);
        }
        if let RetirementPolicy::Waiting(receipt) = &self.retirement_policy {
            match receipt.try_recv() {
                Ok(Ok(())) => self.retirement_policy = RetirementPolicy::Revoked,
                Ok(Err(error)) => {
                    self.retirement_error = Some(error);
                    self.retirement_policy = RetirementPolicy::Failed;
                }
                Err(mpsc::TryRecvError::Empty) if wait_policy => return Ok(None),
                Err(mpsc::TryRecvError::Empty) => {
                    // Shutdown is outside the UI loop. The independent policy
                    // lane must settle before command-lane Detach can revoke it.
                    match receipt.recv() {
                        Ok(Ok(())) => self.retirement_policy = RetirementPolicy::Revoked,
                        Ok(Err(error)) => {
                            self.retirement_error = Some(error);
                            self.retirement_policy = RetirementPolicy::Failed;
                        }
                        Err(_) => {
                            self.retirement_error = Some(transport::mark_outcome_unknown(
                                anyhow::anyhow!(
                                    "pane {pane} view {} policy completion disconnected; outcome unknown; not replayed",
                                    self.view
                                ),
                            ));
                            self.retirement_policy = RetirementPolicy::Failed;
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.retirement_error = Some(transport::mark_outcome_unknown(anyhow::anyhow!(
                        "pane {pane} view {} policy completion disconnected; outcome unknown; not replayed",
                        self.view
                    )));
                    self.retirement_policy = RetirementPolicy::Failed;
                }
            }
        }
        if !drain_ready {
            return Ok(None);
        }
        self.pump.cancel();
        input
            .retire(pane, &self.view, self.retirement_focus_out)
            .map(Some)
    }
}
const CLIPBOARD_CHOICES: ChoiceLabels = ChoiceLabels {
    cancel: "Deny",
    affirm: "Allow",
};

struct DeviceConsent {
    choices: ChoiceRow,
    pane: String,
    view: String,
    state: Consent,
    reply: Option<Operation>,
    reservation: Option<updates::DeviceReservation>,
}
struct RetiringView {
    attached: Attached,
    receipt: updates::Receipt,
}
struct DeviceResponse {
    pane: String,
    view: String,
    receipt: updates::Receipt,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GuideKey {
    context: crate::keyguide::Context,
    max_columns: u16,
    rows: u16,
    sidebar_columns: u16,
    availability: crate::keyguide::Availability,
    management_pending: bool,
    usage_present: bool,
    resize_hint: Option<&'static str>,
}
#[derive(Default)]
struct GuideCache {
    key: Option<GuideKey>,
    content: crate::keyguide::Guide,
    revision: u64,
    usage_available: bool,
}
struct OverlayFocus {
    workspace: Option<String>,
    window: Option<String>,
    pane: Option<String>,
    sidebar: bool,
    tree_target: Option<TreeTarget>,
}
struct AppRuntime {
    jobs: jobs::Scope<Background>,
    input: InputPump,
    state: Controller,
    tree: Arc<Mutex<Tree>>,
    toasts: Arc<Mutex<toast::ToastStack>>,
    diagnostics: Arc<Mutex<diagnostics::Store>>,
    harness_hints: Arc<Mutex<harness_hint::Seen>>,
}
struct HeldKey {
    pane: String,
    view: String,
    release: KeyEvent,
    pending: bool,
}
struct TitleSweepSpan {
    rect: Rect,
    effect: bkpr_tui_framework::animation::TextSweep,
}

/// Stable, themed title ink is retained only across decorative-only wakeups.
/// Every ordinary presentation rebuild replaces it after selection/hover styling.
struct SidebarTitleAnimation {
    clock: bkpr_tui_framework::animation::AnimationClock,
    spans: Vec<TitleSweepSpan>,
    styles: Vec<Style>,
}
impl SidebarTitleAnimation {
    fn new(now: Instant) -> Self {
        Self {
            clock: bkpr_tui_framework::animation::AnimationClock::new(
                now,
                Duration::from_millis(50),
            ),
            spans: Vec::new(),
            styles: Vec::new(),
        }
    }

    fn capture(
        &mut self,
        frame: &bkpr_protocol::Frame,
        titles: &[ProjectSpan],
        theme: &Theme,
        projects: &crate::project_colors::ProjectPalette,
        occluded: impl Fn(Rect) -> bool,
        now: Instant,
    ) {
        self.spans.clear();
        self.styles.clear();
        for title in titles {
            let rect = title.rect;
            if occluded(rect) {
                continue;
            }
            let Some(row) = frame.rows.get(usize::from(rect.y)) else {
                continue;
            };
            let left = usize::from(rect.x).min(row.cells.len());
            let right = usize::from(rect.x.saturating_add(rect.width)).min(row.cells.len());
            let Some(first) = row.cells.get(left).filter(|_| left < right) else {
                continue;
            };
            if !matches!(theme.effective_ink(&first.style), Some(ColorSource::Rgb(_))) {
                continue;
            }
            let Some(color) = projects.color(title.slot) else {
                continue;
            };
            self.spans.push(TitleSweepSpan {
                rect: Rect {
                    width: (right - left) as u16,
                    ..rect
                },
                effect: bkpr_tui_framework::animation::TextSweep {
                    highlight: color.bright(),
                    half_width_cells: 10.0,
                    cells_per_second: 32.0,
                },
            });
            self.styles
                .extend(row.cells[left..right].iter().map(|cell| cell.style.clone()));
        }
        self.clock.set_active(!self.spans.is_empty(), now);
        self.clock.advance(now);
    }

    fn restore(&self, frame: &mut bkpr_protocol::Frame) {
        let mut styles = self.styles.iter();
        for span in &self.spans {
            let row = &mut frame.rows[usize::from(span.rect.y)];
            let left = usize::from(span.rect.x);
            let right = left + usize::from(span.rect.width);
            for cell in &mut row.cells[left..right] {
                cell.style
                    .clone_from(styles.next().expect("retained title style"));
            }
        }
    }

    fn apply(&self, frame: &mut bkpr_protocol::Frame) {
        self.restore(frame);
        for span in &self.spans {
            span.effect.apply_periodic(
                frame,
                span.rect,
                self.clock.elapsed(),
                f64::from(span.rect.width) * 0.5 + 8.0,
            );
        }
    }

    fn timeout(&self, deadline: Instant, now: Instant) -> i32 {
        let deadline = self
            .clock
            .next_deadline()
            .map_or(deadline, |next| next.min(deadline));
        let remaining = deadline.saturating_duration_since(now);
        let millis =
            remaining.as_millis() + u128::from(!remaining.subsec_nanos().is_multiple_of(1_000_000));
        millis.min(i32::MAX as u128) as i32
    }
}

/// One retained hint card and whether it already reached a complete presentation.
struct HintCard {
    id: toast::ToastId,
    key: harness_hint::LaunchKey,
    message: String,
    compact: String,
    presented: bool,
}

struct App {
    socket: Endpoint,
    options: Options,
    spawn_defaults: Option<SpawnDefaults>,
    session_action: Option<SessionAction>,
    namespace: (u64, u64),
    backgrounded: bool,
    notification_source: Option<String>,
    tree: Arc<Mutex<Tree>>,
    tree_press: Option<(TreeTarget, bool)>,
    sidebar_menu: Option<SidebarMenu>,
    sidebar_target: Option<TreeTarget>,
    sidebar_backend_available: bool,
    sidebar_has_workspace: bool,
    registry: RegistrySnapshot,
    state: Controller,
    chat: chat::Chat,
    usage: crate::usage::State,
    roles: roles_ui::State,
    /// Last answer sent by `offer_widgets`.
    widgets_reported: bool,
    views: HashMap<String, Attached>,
    display_runtime: Option<String>,
    graphical_views: HashMap<String, GraphicalView>,
    display_input: Option<graphical_input::Input>,
    physical_display_modifiers: u8,
    display_release_error: Arc<Mutex<Option<anyhow::Error>>>,
    admitted_display: Option<(pixel_view::Fit, bkpr_protocol::display::DisplayGeometry)>,
    retiring: Vec<RetiringView>,
    pane_feedback: HashMap<String, pane_feedback::Feedback>,
    retiring_candidates: Vec<RetiringCandidate>,
    // Drop the spool sender before the job scope can join its workers.
    composer_paste: Option<composer_paste::Capture>,
    jobs: jobs::Scope<Background>,
    management: HashMap<String, ManagementIntent>,
    path_completion: Option<crate::path_completion::Worker>,
    /// Session-local history of working directories used by successful
    /// creations; durable configuration storage belongs to issue #9.
    recent_directories: Vec<PathBuf>,
    selection_epoch: u64,
    presentation_epoch: u64,
    modal_epoch: u64,
    external_warning_presented: bool,
    responses: Vec<DeviceResponse>,
    held: HashMap<String, HeldKey>,
    role_keys: std::collections::HashSet<String>,
    key_events_report_releases: bool,
    input: InputPump,
    input_failures: HashMap<String, [Option<updates::InputFailure>; 3]>,
    view_failures: HashMap<String, ViewFailure>,
    consent: Option<DeviceConsent>,
    answered: HashMap<String, String>,
    deferred: RefCell<VecDeque<updates::ReservedInput>>,
    paste_offer: Option<PasteOffer>,
    paste_target: Option<(String, String)>,
    enhanced_supported: Option<bool>,
    colors: ColorProbe,
    color_query_pending: bool,
    last_button: MouseButton,
    pointer_capture: Option<PointerCapture>,
    retired_overlay_button: Option<MouseButton>,
    sidebar_resize_hover: bool,
    pressed_pointers: RefCell<Vec<PressedPointer>>,
    terminal_selection: selection::State,
    identity_copy: identity_copy::State,
    button_pointer: Option<(&'static str, (u16, u16))>,
    popover_button: Option<crate::popover::ButtonGesture>,
    resizing: resizing::State,
    search: search::State,
    finder: Option<crate::finder::Finder>,
    theme: crate::themes::ThemeId,
    theme_picker: Option<theme_switcher::Picker>,
    recovery: recovery_ui::State,
    image_viewer: Option<image_viewer::ImageViewer>,
    popover: crate::popover::Popover,
    overlays: OverlayStack<OverlayFocus>,
    toasts: Arc<Mutex<toast::ToastStack>>,
    diagnostics: Arc<Mutex<diagnostics::Store>>,
    harness_hints: Arc<Mutex<harness_hint::Seen>>,
    hint_cards: Vec<HintCard>,
    pub(super) session_diagnostic: Option<diagnostics::DiagnosticId>,
    diagnostic_view: Option<diagnostics::Viewer>,
    guide: GuideCache,
    chrome_graphics_enabled: bool,
    fancy_chrome_available: bool,
    pane_padding: u16,
    /// The viewport is too small to show the selected chat pane.
    chat_collapsed: bool,
    notified_focus: Option<(String, String)>,
    focus_intent: Option<FocusIntent>,
    focus_out_pending: HashSet<(String, String)>,
    lease_pending: HashSet<String>,
    layout_activation_pending: Option<u64>,
    host_focused: bool,
}

struct FocusIntent {
    pane: String,
    pending: bool,
}

struct GraphicalView {
    source: GraphicalSourceIdentity,
    view: Option<graphical_view::View>,
    submitted: std::cell::Cell<Option<(pixel_view::Fit, bkpr_protocol::display::DisplayGeometry)>>,
}
impl App {
    fn cancel_button_presses(&mut self) {
        self.button_pointer = None;
        self.popover_button = None;
        self.chat.cancel_button_press();
        self.chat.widgets().release(None);
        self.chat.widgets().pointer(None);
        self.chat.cancel_editor_press();
        self.recovery.cancel_button_press();
        if let Some(form) = &mut self.state.form {
            form.choices.cancel_press();
        }
        if let Some(consent) = &mut self.consent {
            consent.choices.cancel_press();
        }
        self.roles.choices.cancel_press();
        if let Some(finder) = &mut self.finder {
            finder.cancel_copy_press();
        }
        if let Some(viewer) = &mut self.image_viewer {
            viewer.cancel_button_press();
        }
    }

    fn notify(&mut self, message: String) {
        let message = match self
            .notification_source
            .as_deref()
            .filter(|_| self.backgrounded)
        {
            Some(source) => format!("{source}: {message}"),
            None => message,
        };
        self.toasts
            .lock()
            .unwrap()
            .push(&message, Instant::now(), Duration::from_secs(5));
    }

    fn report_failure(&self, summary: &str, error: &anyhow::Error) -> diagnostics::DiagnosticId {
        self.report_details(
            summary,
            &diagnostics::technical(format_args!("{error:#}")),
            diagnostics::Outcome::from_error(error),
            None,
        )
    }

    fn report_details(
        &self,
        summary: &str,
        details: &str,
        outcome: diagnostics::Outcome,
        unknown_summary: Option<&str>,
    ) -> diagnostics::DiagnosticId {
        let unknown = outcome == diagnostics::Outcome::Unknown;
        let summary = if unknown {
            unknown_summary.unwrap_or(summary)
        } else {
            summary
        };
        let mut summary = match self
            .notification_source
            .as_deref()
            .filter(|_| self.backgrounded)
        {
            Some(source) => format!("{source}: {summary}"),
            None => summary.to_owned(),
        };
        if unknown && unknown_summary.is_none() {
            summary.push_str(" Its result couldn't be confirmed. Don't repeat it yet.");
        }
        let (id, message) = {
            let mut store = self.diagnostics.lock().unwrap();
            let id = store.record(&summary, details, outcome);
            (
                id,
                store
                    .get(id)
                    .expect("new diagnostic is retained")
                    .summary
                    .clone(),
            )
        };
        let toast = self.toasts.lock().unwrap().push_with_action(
            &message,
            "Details",
            Instant::now(),
            Duration::from_secs(5),
        );
        self.diagnostics.lock().unwrap().bind_toast(id, toast);
        id
    }

    fn accept_usage(&mut self, snapshot: bkpr_protocol::usage::UsageView) {
        self.usage.update(snapshot);
        while let Some(source) = self.usage.next_version_warning() {
            let requirement = source
                .report
                .version_requirement
                .as_ref()
                .expect("claimed native version requirement");
            let name = source.harness.display_name();
            let actual = requirement.actual_version.as_deref().unwrap_or("unknown");
            let minimum = &requirement.minimum_version;
            let summary = format!(
                "{name} usage limits require {minimum} or newer (running version {actual})."
            );
            let details = diagnostics::technical(format_args!(
                "{name} reported an unsupported usage API/version.\nRunning version: {actual}\nRequired minimum: {minimum}\nPane: {}\nLaunch: {}\nUpdate the harness manually. Bkpr did not change installed programs or settings.",
                source.pane_id, source.launch_id,
            ));
            self.report_details(
                &summary,
                &details,
                diagnostics::Outcome::NotApplicable,
                None,
            );
        }
    }

    fn fail_view(&mut self, pane: String, summary: &str, error: &anyhow::Error) {
        let diagnostic = self.report_failure(summary, error);
        self.retire_pane_feedback(&pane);
        self.view_failures.insert(
            pane,
            ViewFailure {
                summary: summary.to_owned(),
                diagnostic,
            },
        );
    }

    fn latest_diagnostic(&self) -> Option<diagnostics::DiagnosticId> {
        let preferred = self.state.focused.as_ref().and_then(|pane| {
            self.view_failures
                .get(pane)
                .map(|failure| failure.diagnostic)
        });
        let store = self.diagnostics.lock().unwrap();
        if let Some(id) = self.session_diagnostic {
            return store.get(id).map(|incident| incident.id);
        }
        preferred
            .filter(|id| store.get(*id).is_some())
            .or_else(|| store.latest())
    }

    fn diagnostic_active(&self) -> bool {
        self.diagnostic_view.is_some() && self.overlays.keyboard_owner() == Some("ui:diagnostics")
    }

    fn diagnostic_geometry(size: Size) -> OverlayPlacement {
        OverlayPlacement::centered(
            size,
            (size.cols.saturating_mul(3) / 4).clamp(24, 100),
            (size.rows.saturating_mul(3) / 4).max(6),
        )
    }

    fn open_diagnostic(&mut self, id: diagnostics::DiagnosticId) -> Result<()> {
        self.retire_display_inspection();
        self.cancel_button_presses();
        self.state.prefix = false;
        self.diagnostic_view = Some(diagnostics::Viewer::new(id));
        self.overlays.present(
            "ui:diagnostics",
            OverlayPlacement {
                outer: Rect::default(),
                content: Rect::default(),
            },
            OverlayPolicy::MODAL,
            None,
        );
        self.notify_focus()
    }

    fn close_diagnostic(&mut self) -> Result<()> {
        self.diagnostic_view = None;
        self.overlays.remove("ui:diagnostics");
        self.notify_focus()
    }

    fn toast_timeout(&self, timeout: i32, now: Instant) -> i32 {
        let deadline = self.toasts.lock().unwrap().next_deadline();
        deadline.map_or(timeout, |deadline| {
            let remaining = deadline.saturating_duration_since(now);
            let millis =
                remaining.as_millis() + u128::from(remaining.subsec_nanos() % 1_000_000 != 0);
            timeout.min(millis.min(i32::MAX as u128) as i32)
        })
    }

    fn screen_geometry(&self, size: Size) -> (Rect, Rect) {
        screen_geometry(size, self.state.sidebar.preferred_columns)
    }
    fn sidebar_resize_blocked(&self) -> bool {
        !self.host_focused
            || self.state.form.is_some()
            || self.picker_open()
            || self.consent_prompt_open()
    }
    fn sidebar_resize_handle(&self, size: Size, x: u16, y: u16) -> bool {
        let sidebar = self.screen_geometry(size).0;
        sidebar.width > 0
            && y < size.rows
            && (x == sidebar.width || x.checked_add(1) == Some(sidebar.width))
    }
    fn validate_sidebar_resize(&mut self, size: Size) {
        if matches!(
            self.pointer_capture,
            Some(PointerCapture::SidebarResize { size: original, .. })
                if original != size || self.sidebar_resize_blocked()
        ) {
            self.pointer_capture = Some(PointerCapture::Ui);
        }
        if self.sidebar_resize_blocked() {
            self.sidebar_resize_hover = false;
        }
    }
    fn begin_sidebar_resize(&mut self, size: Size, x: u16, y: u16) -> bool {
        if self.sidebar_resize_blocked() || !self.sidebar_resize_handle(size, x, y) {
            return false;
        }
        self.retire_resize();
        self.clear_tree_pointer();
        self.pointer_capture = Some(PointerCapture::SidebarResize {
            size,
            offset: i32::from(x) - i32::from(self.screen_geometry(size).0.width),
        });
        self.sidebar_resize_hover = true;
        true
    }
    fn resize_overlay_blocked(&self, size: Size, x: u16, y: u16) -> bool {
        let mut blocked = false;
        for layer in self.overlays.layers() {
            if layer.policy.modal {
                return true;
            }
            if layer.policy.pointer && layer.covers(x, y) {
                let rim = !layer.placement.content.contains(x, y)
                    && ((layer.id == crate::popover::SURFACE_ID && x == layer.placement.outer.x)
                        || (matches!(layer.id, "ui:guide" | crate::usage::SURFACE_ID)
                            && self.sidebar_resize_handle(size, x, y)));
                blocked = !rim;
            }
        }
        blocked
    }

    fn begin_modal(&mut self) {
        self.cancel_path_completion();
        self.retire_display_inspection();
        self.external_warning_presented = false;
        self.cancel_recovery();
        if let Some(input) = self.display_input.as_mut() {
            input.release();
        }
        self.restore_theme_preview();
        if self.state.form.is_none() && !self.picker_open() {
            self.overlays.remove("ui:modal");
        }
        self.overlays.present(
            "ui:modal",
            OverlayPlacement {
                outer: Rect::default(),
                content: Rect::default(),
            },
            OverlayPolicy::MODAL,
            Some(OverlayFocus {
                workspace: self.state.workspace.clone(),
                window: self.state.window.clone(),
                pane: self.state.focused.clone(),
                sidebar: self.state.sidebar.active,
                tree_target: self.sidebar_target.clone(),
            }),
        );
        self.overlays.remove(crate::popover::SURFACE_ID);
        self.overlays.remove("ui:guide");
    }
    fn cancel_modal(&mut self) {
        if self
            .state
            .form
            .as_ref()
            .is_some_and(|form| !form.can_dismiss())
        {
            return;
        }
        self.cancel_path_completion();
        self.chat.close_editor();
        self.cancel_recovery();
        let clipboard_paths = matches!(
            self.state.form.as_ref().map(|form| &form.kind),
            Some(FormKind::ConfirmClipboardPaths(_))
        );
        self.state.cancel();
        if clipboard_paths {
            self.cancel_composer_path_confirmation();
        }
        self.restore_theme_preview();
        self.finder = None;
        if let Some(focus) = self.overlays.remove("ui:modal") {
            self.state.workspace = focus.workspace;
            self.state.window = focus.window;
            self.state.focused = focus.pane;
            {
                let mut tree = self.tree.lock().unwrap();
                tree.active = focus.sidebar;
                if let Some(target) = focus.tree_target {
                    tree.restore_focus(target);
                }
            }
        }
        self.state.reconcile(&self.registry);
        self.synchronize_tree_focus();
    }
    fn zoom_available(registry: &RegistrySnapshot, target: &SidebarTarget) -> bool {
        let SidebarTarget::Pane { workspace, pane } = target else {
            return false;
        };
        let Some(workspace) = registry
            .workspaces
            .iter()
            .find(|candidate| candidate.id == *workspace)
        else {
            return false;
        };
        let window_id = crate::controller::owned_pane(registry, pane)
            .filter(|owned| owned.workspace == workspace.id)
            .map(|owned| owned.window);
        window_id.is_some_and(|window_id| {
            workspace
                .windows
                .iter()
                .find(|window| window.id == window_id)
                .is_some_and(|window| {
                    crate::controller::zoomable_layout(window.layout.as_ref(), pane)
                })
        })
    }
    fn zoom_target_available(&self, target: &TreeTarget) -> bool {
        let TreeNode::Native(native) = &target.node else {
            return false;
        };
        let tree = self.tree.lock().unwrap();
        if let Some(session) = tree.session(target.owner) {
            Self::zoom_available(&session.registry, native)
        } else if target.owner == self.tree_owner() {
            Self::zoom_available(&self.registry, native)
        } else {
            false
        }
    }
    fn toggle_zoom(&mut self) -> Result<()> {
        self.retire_resize();
        if self.state.toggle_zoom(&self.registry) {
            self.presentation_epoch = self.presentation_epoch.wrapping_add(1);
            self.select_current_lease();
            self.sync_chat();
            Ok(())
        } else {
            bail!("focused pane already fills this window")
        }
    }
    fn toggle_chrome(&mut self) {
        self.chrome_graphics_enabled = !self.chrome_graphics_enabled;
        self.notify(
            if self.chrome_graphics_enabled {
                "Fancy chrome requested"
            } else {
                "Normal chrome"
            }
            .into(),
        );
    }
    fn enter_sidebar(&mut self) {
        self.chat.set_channel_chooser(false);
        self.retire_resize();
        self.selection_focus_lost();
        self.close_search();
        self.tree.lock().unwrap().enter();
        self.synchronize_tree_focus();
    }
    fn tree_owner(&self) -> TreeOwner {
        TreeOwner {
            slot: self.namespace.0.saturating_sub(1) as usize,
            generation: self.namespace.1,
        }
    }
    pub(super) fn synchronize_tree_focus(&mut self) {
        let owner = self.tree_owner();
        let tree = self.tree.lock().unwrap();
        self.sidebar_target = tree.cursor.clone();
        self.state.sidebar.preferred_columns = tree.preferred_columns;
        self.state.sidebar.active = tree.active;
        self.state.sidebar.cursor = tree.cursor.as_ref().and_then(|target| {
            if target.owner != owner {
                return None;
            }
            match &target.node {
                TreeNode::Native(native) => Some(native.clone()),
                TreeNode::Session => None,
            }
        });
        self.state.sidebar.hover = tree.hover.as_ref().and_then(|target| {
            if target.owner != owner {
                return None;
            }
            match &target.node {
                TreeNode::Native(native) => Some(native.clone()),
                TreeNode::Session => None,
            }
        });
        let selected = tree
            .cursor
            .as_ref()
            .and_then(|target| tree.session(target.owner))
            .or_else(|| tree.session(owner));
        self.sidebar_backend_available =
            selected.is_some_and(|session| session.group.status == SessionStatus::Online);
        self.sidebar_has_workspace =
            selected.is_some_and(
                |session| match tree.cursor.as_ref().map(|target| &target.node) {
                    Some(TreeNode::Native(target)) => session
                        .registry
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.id == target.workspace()),
                    _ => session.workspace.as_ref().is_some_and(|id| {
                        session
                            .registry
                            .workspaces
                            .iter()
                            .any(|workspace| &workspace.id == id)
                    }),
                },
            );
    }
    pub(super) fn leave_sidebar(&mut self) {
        self.finish_sidebar(false);
    }

    fn finish_sidebar(&mut self, preserve_hover: bool) {
        self.usage.focused = false;
        {
            let mut tree = self.tree.lock().unwrap();
            tree.active = false;
            if !preserve_hover {
                tree.hover(None);
                tree.pointer_row = None;
            }
            tree.leave_session_roots(self.tree_owner());
            tree.follow_active(self.tree_owner());
        }
        self.synchronize_tree_focus();
    }
    pub(super) fn enter_sessions(&mut self) {
        self.clear_tree_pointer();
        self.enter_sidebar();
        let owner = self.tree_owner();
        self.tree.lock().unwrap().jump_session(owner);
        self.synchronize_tree_focus();
    }
    fn open_sidebar_menu(&mut self, row: Option<TreeTarget>, anchor: (u16, u16), size: Size) {
        use crate::keyguide::Action;
        use bkpr_tui_framework::context_menu::{ContextMenu, Item};
        let item = |icon, label, action| Item {
            icon,
            label,
            action,
        };
        let empty = row.is_none();
        let target = row.unwrap_or_else(|| TreeTarget {
            owner: self.tree_owner(),
            node: TreeNode::Session,
        });
        let tree = self.tree.lock().unwrap();
        let Some(session) = tree.session(target.owner) else {
            return;
        };
        let mut actions = Vec::new();
        let native = matches!(target.node, TreeNode::Native(_));
        let display = match &target.node {
            TreeNode::Native(SidebarTarget::Pane { pane, .. }) => session
                .registry
                .graphical_panes
                .iter()
                .find(|entry| &entry.id == pane),
            _ => None,
        };
        if native {
            actions.push(item("󰏌", "Open", Action::ActivateSelected));
            let chat = matches!(&target.node, TreeNode::Native(SidebarTarget::Pane { pane, .. })
                if session.registry.chat_panes.iter().any(|entry| &entry.id == pane));
            if !self.options.read_only && display.is_none() && !chat {
                actions.push(item("󰏫", "Rename", Action::RenameSelected));
            }
        }
        if let TreeNode::Native(native) = &target.node
            && let SidebarTarget::Pane { pane, .. } = native
            && Self::zoom_available(&session.registry, native)
        {
            let zoomed =
                target.owner == self.tree_owner() && self.state.zoom_pane() == Some(pane.as_str());
            actions.push(item(
                if zoomed { "󰡍" } else { "󰊓" },
                if zoomed { "Unzoom pane" } else { "Zoom pane" },
                Action::ToggleZoom,
            ));
        }
        if self.options.read_only
            && matches!(target.node, TreeNode::Native(SidebarTarget::Pane { .. }))
            && tree.rows.iter().any(|row| {
                row.target.as_ref() == Some(&target)
                    && matches!(
                        row.kind,
                        crate::tree::Kind::Native(crate::controller::SidebarRowKind::Pane {
                            projected: false,
                            ..
                        })
                    )
            })
        {
            return;
        }
        if !empty && let Some(collapse) = tree.menu_fold(&target) {
            let (icon, label) = if collapse {
                ("󰅀", "Collapse")
            } else {
                ("󰅂", "Expand")
            };
            actions.push(item(icon, label, Action::ToggleFoldSidebar));
        }
        if let TreeNode::Native(SidebarTarget::Workspace(_)) = &target.node {
            actions.push(item(
                crate::controller::CHAT,
                "Open chat pane",
                Action::OpenChat,
            ));
        }
        if !self.options.read_only {
            match &target.node {
                TreeNode::Session if session.group.status == SessionStatus::Online => {
                    actions.push(item("󰉕", "New workspace", Action::CreateWorkspace))
                }
                TreeNode::Native(SidebarTarget::Workspace(_)) => {
                    actions.push(item("󰐕", "New window", Action::CreateTerminal));
                }
                _ => {}
            }
            if matches!(
                target.node,
                TreeNode::Native(SidebarTarget::Pane { .. } | SidebarTarget::Window { .. })
            ) {
                actions.push(item("󰍹", "Attach display", Action::AttachDisplay));
                actions.push(item("󰐕", "Launch graphical app", Action::LaunchDisplay));
            }
            if display.is_some_and(|entry| entry.managed) {
                actions.push(item(
                    "󰍹",
                    "Take display control",
                    Action::TakeDisplayControl,
                ));
                actions.push(item(
                    "󰁍",
                    "Grant display control",
                    Action::GrantDisplayControl,
                ));
            }
            if native {
                actions.push(item("󰅖", "Close", Action::CloseSelected));
            } else if !empty && session.can_stop {
                actions.push(item("󰅖", "Stop session", Action::StopSession));
            }
        }
        drop(tree);
        let widget = ContextMenu::new(anchor, 22, actions);
        let Some(placement) = widget.placement(size) else {
            return;
        };
        self.retire_display_inspection();
        self.overlays.remove(crate::popover::SURFACE_ID);
        self.overlays
            .present(SIDEBAR_MENU, placement, OverlayPolicy::MODAL, None);
        self.sidebar_menu = Some(SidebarMenu { target, widget });
    }

    fn close_sidebar_menu(&mut self) {
        self.overlays.remove(SIDEBAR_MENU);
        self.sidebar_menu = None;
    }

    fn choose_sidebar_menu(&mut self, action: crate::keyguide::Action, size: Size) {
        let Some(menu) = self.sidebar_menu.take() else {
            return;
        };
        self.overlays.remove(SIDEBAR_MENU);
        let mut tree = self.tree.lock().unwrap();
        if match menu.target.node {
            TreeNode::Session => tree.session(menu.target.owner).is_none(),
            TreeNode::Native(_) => !tree
                .rows
                .iter()
                .any(|row| row.target.as_ref() == Some(&menu.target)),
        } {
            return;
        }
        if action == crate::keyguide::Action::ToggleFoldSidebar {
            tree.toggle_menu_fold(menu.target);
            drop(tree);
            self.synchronize_tree_focus();
        } else {
            self.session_action = Some(SessionAction::Tree {
                target: menu.target,
                action,
                size,
                preserve_hover: false,
            });
        }
    }

    fn emit_tree_action(&mut self, action: crate::keyguide::Action, size: Size) {
        let target = self.sidebar_target.clone().or_else(|| {
            self.sidebar_backend_available.then(|| TreeTarget {
                owner: self.tree_owner(),
                node: TreeNode::Session,
            })
        });
        if let Some(target) = target {
            self.session_action = Some(SessionAction::Tree {
                target,
                action,
                size,
                preserve_hover: false,
            });
        }
    }
    pub(super) fn clear_tree_pointer(&mut self) {
        {
            let mut tree = self.tree.lock().unwrap();
            tree.hover(None);
            tree.pointer_row = None;
        }
        self.synchronize_tree_focus();
    }
    fn defaults(&self) -> Result<&SpawnDefaults> {
        self.spawn_defaults
            .as_ref()
            .context("session has no validated launch defaults")
    }

    fn supports_action(&self, action: crate::keyguide::Action) -> bool {
        self.supports_action_at(action, None)
    }

    fn modal_content_size_for(&self, screen: Option<Size>) -> Option<Size> {
        match screen {
            Some(screen) => Some(self.modal_geometry(screen).1.size(screen)),
            None => self.overlays.layer("ui:modal").map(|layer| Size {
                cols: layer.placement.content.width,
                rows: layer.placement.content.height,
                cell_width: 0,
                cell_height: 0,
            }),
        }
    }

    fn supports_action_at(&self, action: crate::keyguide::Action, size: Option<Size>) -> bool {
        use crate::keyguide::Action;
        if action == Action::FocusUsage {
            return self.state.sidebar.active && self.guide.usage_available;
        }
        if matches!(action, Action::AttachDisplay | Action::LaunchDisplay) {
            return !self.options.read_only
                && self.display_runtime.is_some()
                && (self.state.sidebar.active
                    || self.state.current_window(&self.registry).is_some());
        }
        if matches!(
            action,
            Action::TakeDisplayControl | Action::GrantDisplayControl
        ) {
            return !self.options.read_only && self.focused_display_target().is_some();
        }
        if action == Action::ShowDiagnostics {
            return self.latest_diagnostic().is_some();
        }
        if action == Action::Chat(crate::keyguide::ChatAction::Choose)
            && matches!(
                self.guide_context(),
                crate::keyguide::Context::ChatAssignment
                    | crate::keyguide::Context::ChatInvite
                    | crate::keyguide::Context::ChatDropdown
            )
        {
            return self.chat.picker_available(self.options.read_only) || self.chat.picker_open();
        }
        if let Action::Chat(action) = action {
            return self.chat.supports(action, self.options.read_only);
        }
        if self.chat_active()
            && !self.state.sidebar.active
            && matches!(
                action,
                Action::StartHistory
                    | Action::StartSearch
                    | Action::ProjectDetails
                    | Action::ReopenPane
            )
        {
            return false;
        }
        if self.diagnostic_active() {
            return matches!(action, Action::Navigate(_) | Action::Cancel);
        }
        if self.image_viewer.is_some() {
            return action == Action::Cancel;
        }
        if !self.clipboard_prompt_open()
            && self.role_prompt().is_some()
            && matches!(
                action,
                Action::CycleChoice
                    | Action::ActivateChoice
                    | Action::ApproveRole
                    | Action::DenyRole
            )
        {
            return self.roles.choices_actionable();
        }
        if matches!(action, Action::CycleChoice | Action::ActivateChoice) {
            return self.consent_prompt_open()
                || self.state.form.as_ref().is_some_and(|form| {
                    form.kind.choices().is_some()
                        && (form.can_dismiss() || form.can_affirm(self.options.read_only))
                });
        }
        if let Some(form) = &self.state.form {
            if action == Action::Cancel {
                return form.can_dismiss();
            }
            if form.pending.is_some()
                || form.ambiguous
                || (matches!(form.kind, FormKind::StopSession(_)) && form.error.is_some())
            {
                return false;
            }
            if action == Action::Submit {
                if self.options.read_only {
                    return false;
                }
                if matches!(
                    form.kind,
                    FormKind::DisplayControl { .. } | FormKind::ReopenPane { .. }
                ) {
                    return self.modal_content_size_for(size).is_some_and(|size| {
                        modal_form::selection_reviewable(form, size, &self.registry)
                    });
                }
                return true;
            }
            if matches!(action, Action::Navigate(_)) && form.kind.has_directory() {
                if !form.fields.completion_navigation_available() {
                    return false;
                }
                return self
                    .modal_content_size_for(size)
                    .is_some_and(|size| modal_form::completion_rect(form, size).is_some());
            }
        }
        if action == Action::Submit {
            if let Some(picker) = &self.theme_picker {
                return picker.list.selected().is_some();
            }
            if let Some(finder) = &self.finder {
                return finder.selected_target().is_some();
            }
        }
        if self.recovery.open() && action == Action::Submit {
            return !self.options.read_only && self.recovery.can_resume();
        } else if self.recovery.open() && action == Action::RefreshRecovery {
            return !self.recovery.starting();
        }
        let backend_available = if self.state.sidebar.active {
            self.sidebar_backend_available
        } else {
            self.spawn_defaults.is_some() && !self.socket.is_revoked()
        };
        if !backend_available {
            if matches!(action, Action::ToggleZoom | Action::ExitZoom) {
                return self.state.zoomed();
            }
            return matches!(
                action,
                Action::CommandPrefix
                    | Action::Detach
                    | Action::EnterSessions
                    | Action::ReconnectSession
                    | Action::ToggleSidebar
                    | Action::LeaveSidebar
                    | Action::Navigate(_)
                    | Action::FoldSidebar
                    | Action::UnfoldSidebar
                    | Action::ToggleFoldSidebar
                    | Action::ActivateSelected
                    | Action::OpenThemes
                    | Action::ToggleChrome
                    | Action::Cancel
                    | Action::Submit
                    | Action::Edit(_)
                    | Action::CycleView
                    | Action::CycleField
            );
        }
        if self
            .state
            .form
            .as_ref()
            .is_some_and(|form| form.pending.is_some() || form.ambiguous)
            && !matches!(action, Action::Detach)
        {
            return false;
        }
        match action {
            Action::StopSession => {
                !self.options.read_only
                    && self.state.sidebar.active
                    && self.sidebar_target.as_ref().is_some_and(|target| {
                        target.node == TreeNode::Session
                            && self
                                .tree
                                .lock()
                                .unwrap()
                                .session(target.owner)
                                .is_some_and(|session| session.can_stop)
                    })
            }
            Action::RefreshCi => {
                !self.options.read_only
                    && self.state.sidebar.active
                    && self.popover.refresh_available(&self.tree.lock().unwrap())
            }
            Action::CommandPrefix => !self.resize_capturing() || self.resize_dragging(),
            Action::Resize { .. } => !self.options.read_only && !self.resize_dragging(),
            Action::CreateTerminal => {
                !self.options.read_only
                    && if self.state.sidebar.active {
                        self.sidebar_has_workspace
                    } else {
                        self.state.current(&self.registry).is_some()
                    }
            }
            Action::CloseSelected => {
                !self.options.read_only
                    && self
                        .sidebar_target
                        .as_ref()
                        .is_some_and(|target| matches!(target.node, TreeNode::Native(_)))
            }
            Action::CreateWorkspace
            | Action::RenameSelected
            | Action::ReopenPane
            | Action::SplitHorizontal
            | Action::SplitVertical
            | Action::RemovePaneFromLayout
            | Action::MovePane(_) => !self.options.read_only,
            Action::OpenChat => self.state.current(&self.registry).is_some(),
            Action::MoveChat => !self.options.read_only && self.state.focused.is_some(),
            Action::StartResize => !self.options.read_only && !self.state.zoomed(),
            Action::ToggleZoom if self.state.sidebar.active => self
                .sidebar_target
                .as_ref()
                .is_some_and(|target| self.zoom_target_available(target)),
            Action::ToggleZoom => self.state.can_toggle_zoom(&self.registry),
            Action::ExitZoom => self.state.zoomed(),
            Action::CopySelection => {
                self.options.clipboard_policy != "deny"
                    && (!self.chat_active()
                        || self.history_selection_owner() && self.chat.can_copy_history())
            }
            Action::SendPrefix => {
                !self.options.read_only && !self.state.sidebar.active && !self.search_open()
            }
            Action::Submit => self
                .state
                .form
                .as_ref()
                .is_none_or(|form| form.pending.is_none() && !form.ambiguous),
            _ => true,
        }
    }
    fn binding_action(
        &self,
        context: crate::keyguide::Context,
        event: &KeyEvent,
    ) -> Result<Option<crate::keyguide::Action>> {
        let action = crate::keyguide::lookup_with(context, event, |_| true);
        if let Some(action) = action
            && !self.supports_action(action)
        {
            if self.options.read_only {
                bail!(
                    "read-only client: {} is unavailable",
                    action.description(context)
                );
            }
            bail!(
                "{} is unavailable with the current backend/context",
                action.description(context)
            );
        }
        Ok(action)
    }
    fn guide_context(&self) -> crate::keyguide::Context {
        use crate::keyguide::{Context, ContextState, ModalContext};
        let modal = if self.image_viewer.is_some() {
            Some(ModalContext::ImageViewer)
        } else if self.diagnostic_active() {
            Some(ModalContext::Details)
        } else if self.sidebar_menu.is_some() {
            Some(ModalContext::Menu)
        } else if self.clipboard_prompt_open() {
            Some(ModalContext::ClipboardConsent)
        } else if self.role_prompt().is_some() {
            Some(ModalContext::RoleConsent)
        } else if let Some(form) = &self.state.form {
            Some(match form.kind {
                FormKind::CreateWorkspace | FormKind::CreateWindow => ModalContext::Create,
                FormKind::RenameWorkspace | FormKind::RenameWindow | FormKind::RenamePane => {
                    ModalContext::Edit
                }
                FormKind::TerminatePane
                | FormKind::CloseWorkspace
                | FormKind::CloseWindow
                | FormKind::StopSession(_)
                | FormKind::ConfirmClipboardPaths(_) => ModalContext::Confirmation,
                FormKind::ProjectDetails => ModalContext::Details,
                FormKind::ReopenPane { .. } => ModalContext::Chooser,
                FormKind::CreateDisplay { managed: true, .. } => ModalContext::Create,
                FormKind::CreateDisplay { managed: false, .. } => ModalContext::Edit,
                FormKind::CloseDisplay { .. } => ModalContext::Confirmation,
                FormKind::DisplayControl { .. } => ModalContext::Chooser,
            })
        } else if self.finder.is_some() {
            Some(ModalContext::Finder)
        } else if self.theme_picker.is_some() {
            Some(ModalContext::Theme)
        } else if self.recovery.open() {
            Some(if self.recovery.list_focused() {
                ModalContext::Recovery
            } else {
                ModalContext::RecoveryDetails
            })
        } else {
            None
        };
        if modal.is_none()
            && !self.state.prefix
            && !self.resize_capturing()
            && self.state.sidebar.active
            && self.usage.focused
        {
            return Context::Usage;
        }
        if modal.is_none()
            && !self.state.prefix
            && !self.resize_capturing()
            && self.state.sidebar.active
            && self
                .sidebar_target
                .as_ref()
                .is_some_and(|target| matches!(target.node, TreeNode::Session))
        {
            return Context::Sessions;
        }
        let context = ContextState {
            modal,
            resizing: self.resize_capturing() && !self.state.prefix,
            prefix: self.state.prefix,
            searching: self.search_open(),
            sidebar: self
                .state
                .sidebar
                .active
                .then_some(self.sidebar_target.is_some()),
            history: self.focused_history(),
            zoomed: self.state.zoomed(),
        }
        .context();
        if matches!(context, Context::Application | Context::Zoomed) && self.chat_active() {
            if self.chat.picker_open() {
                Context::ChatDropdown
            } else if let transcript @ (Context::ChatQuestion
            | Context::ChatQuestionReview
            | Context::ChatComposerResumed
            | Context::ChatAttachment { .. }) = self.chat.context()
            {
                transcript
            } else if self.chat.slash_completing() {
                Context::ChatSlash
            } else if self.chat.picker_available(self.options.read_only) {
                if self.chat.assignment_selected() {
                    Context::ChatAssignment
                } else if self.chat.context() == Context::Chat {
                    Context::ChatInvite
                } else {
                    self.chat.context()
                }
            } else {
                self.chat.context()
            }
        } else {
            context
        }
    }
    fn guide_body_limit(&self, size: Size) -> usize {
        let available = size
            .rows
            .saturating_sub(6 * u16::from(self.usage.len() != 0));
        let tree_rows = available.div_ceil(2).min(4);
        available
            .saturating_sub(tree_rows)
            .saturating_sub(popup::Layout::height(0)) as usize
    }

    fn usage_capacity(&self, size: Size) -> bool {
        let sidebar = self.screen_geometry(size).0;
        let guide_rows = self.guide_body_limit(size);
        let guide = (guide_rows > 0).then(|| {
            let height = popup::Layout::height(guide_rows).min(size.rows);
            Rect {
                y: size.rows - height,
                height,
                ..sidebar
            }
        });
        self.usage_layout_in(size, self.usage_area_with_guide(size, guide))
            .is_some()
    }

    fn refresh_guide(&mut self, size: Size) {
        self.guide.usage_available = self.usage_capacity(size);
        if !self.guide.usage_available {
            self.usage.focused = false;
        }
        let context = self.guide_context();
        let availability = crate::keyguide::Availability::new(context, |action| {
            self.supports_action_at(action, Some(size))
        });
        let sidebar_columns = self.screen_geometry(size).0.width;
        let max_columns = if self.chrome_graphics_enabled && self.fancy_chrome_available {
            size.cols
        } else {
            sidebar_columns
        };
        let key = GuideKey {
            context,
            max_columns,
            rows: size.rows,
            sidebar_columns,
            availability,
            usage_present: self.usage.len() != 0,
            management_pending: !self.management.is_empty(),
            resize_hint: self.resize_hint(),
        };
        if self.guide.key != Some(key) {
            let max_rows = self.guide_body_limit(size);
            let notice = self.resize_hint().or_else(|| {
                (!self.management.is_empty())
                    .then_some("Operation pending; other panes remain interactive")
            });
            let content = crate::keyguide::render_with(
                context,
                sidebar_columns,
                max_columns,
                max_rows,
                |action| availability.contains(action),
                notice,
            );
            self.guide = GuideCache {
                key: Some(key),
                content,
                revision: self.guide.revision.wrapping_add(1),
                usage_available: self.guide.usage_available,
            };
        }
    }
    fn guide_geometry(&self, size: Size) -> Option<Rect> {
        let sidebar = self.screen_geometry(size).0;
        popup::Layout::bottom(
            Rect {
                y: 0,
                width: size.cols.saturating_sub(sidebar.x),
                height: size.rows,
                ..sidebar
            },
            self.guide.content.columns,
            size.rows,
            self.guide.content.expanded.len(),
        )
        .map(popup::Layout::outer)
    }
    fn guide_rows(&self, size: Size) -> u16 {
        self.usage_layout(size)
            .map(|layout| layout.outer())
            .or_else(|| self.guide_geometry(size))
            .map_or(0, |rect| size.rows.saturating_sub(rect.y))
    }

    fn usage_area(&self, size: Size) -> Rect {
        self.usage_area_with_guide(size, self.guide_geometry(size))
    }

    fn usage_area_with_guide(&self, size: Size, guide: Option<Rect>) -> Rect {
        let sidebar = self.screen_geometry(size).0;
        let bottom = guide.map_or(size.rows, |rect| rect.y);
        let width = guide.map_or(sidebar.width, |rect| {
            rect.width.min(sidebar.width.saturating_add(1))
        });
        Rect {
            x: sidebar.x,
            y: 2.min(bottom),
            width,
            height: bottom.saturating_sub(2),
        }
    }

    fn usage_layout(&self, size: Size) -> Option<metric_card::Layout> {
        self.usage_layout_in(size, self.usage_area(size))
    }

    fn usage_layout_in(&self, size: Size, area: Rect) -> Option<metric_card::Layout> {
        let popup = popup::Layout::bottom(
            area,
            area.width,
            area.height.saturating_sub(4).min((size.rows / 2).max(4)),
            self.usage.len(),
        )?;
        Some(metric_card::Layout::new(
            popup,
            self.usage.len(),
            self.usage.viewport(),
        ))
    }

    fn refresh_usage_focus(&mut self) {
        if self.chat_active()
            && let Some(workspace) = self.chat.workspace()
        {
            self.usage.focus_workspace(workspace, &self.registry);
            return;
        }
        let launch = self
            .state
            .focused
            .as_ref()
            .and_then(|id| self.registry.panes.iter().find(|pane| &pane.id == id))
            .and_then(|pane| {
                recognized_harness(
                    pane,
                    self.views
                        .get(&pane.id)
                        .and_then(|view| view.live_metadata()),
                )
            })
            .and_then(|harness| harness.managed.as_ref())
            .map(|managed| managed.launch_id.as_str());
        self.usage.focus(launch);
    }

    fn guide_accent(&self) -> Option<u8> {
        match self.guide_context() {
            crate::keyguide::Context::Sidebar { .. } | crate::keyguide::Context::Sessions => {
                Some(4)
            }
            crate::keyguide::Context::CommandPrefix
            | crate::keyguide::Context::Resize
            | crate::keyguide::Context::History
            | crate::keyguide::Context::Search => Some(3),
            _ => None,
        }
    }

    fn popup_rim(&self, fill: ColorSource, backdrop: ColorSource) -> window::PopupRim {
        use window::PopupRim;
        // Keep the existing fallback while fancy material is in flight.
        if self.chrome_graphics_enabled && self.fancy_chrome_available {
            return PopupRim::Outline;
        }
        let backdrop = if backdrop == ColorSource::Default {
            self.colors.background.map_or(backdrop, ColorSource::Rgb)
        } else {
            backdrop
        };
        PopupRim::between(fill, backdrop)
    }

    fn sidebar_menu_rim(
        &self,
        outer: Rect,
        divider: u16,
        fill: ColorSource,
        sidebar: ColorSource,
        pane: ColorSource,
    ) -> window::PopupRim {
        use window::PopupRim;
        if outer.x < divider && self.popup_rim(fill, sidebar) == PopupRim::Outline {
            return PopupRim::Outline;
        }
        if outer.x.saturating_add(outer.width) > divider {
            self.popup_rim(fill, pane)
        } else {
            PopupRim::Fill
        }
    }

    fn local_repeat(&self, event: &KeyEvent) -> bool {
        if self.chat_active()
            && !self.state.prefix
            && !self.state.sidebar.active
            && self.state.form.is_none()
            && !self.picker_open()
        {
            return true;
        }
        use crate::keyguide::{self, Action, Context};
        let context = self.guide_context();
        matches!(
            keyguide::lookup_with(context, event, |action| self.supports_action(action)),
            Some(
                Action::Navigate(_) | Action::Edit(_) | Action::History(_) | Action::Resize { .. }
            )
        ) || (matches!(
            context,
            Context::Create | Context::Edit | Context::Finder | Context::Theme
        ) && event.modifiers & 14 == 0
            && event.text.chars().any(|ch| !ch.is_control()))
    }
    fn begin_finder(&mut self) {
        self.begin_modal();
        self.retire_resize();
        self.selection_focus_lost();
        self.close_search();
        self.popover.hide();
        let tree = self.tree.lock().unwrap();
        self.finder = Some(crate::finder::Finder::new(
            &self.registry,
            self.state.focused.as_deref(),
            tree.project_slots(self.tree_owner()),
            |pane| self.views.get(pane).and_then(|view| view.live_metadata()),
        ));
    }
    fn finder_intent(&mut self, intent: crate::finder::FinderIntent) -> Result<()> {
        match intent {
            crate::finder::FinderIntent::None => {}
            crate::finder::FinderIntent::Cancel => self.cancel_modal(),
            crate::finder::FinderIntent::CopyIdentity(target) => {
                self.queue_identity_copy(self.tree_owner(), target, identity_copy::Source::Finder);
            }
            crate::finder::FinderIntent::Activate(target) => {
                self.finder = None;
                self.overlays.remove("ui:modal");
                if let Some(workspace) = target.workspace_id {
                    self.activate_sidebar(
                        SidebarTarget::Pane {
                            workspace,
                            pane: target.pane_id,
                        },
                        false,
                    )?;
                } else {
                    self.show_existing(target.pane_id)?;
                    self.leave_sidebar();
                }
            }
        }
        Ok(())
    }
    fn picker_sections(&self, size: Size) -> Option<bkpr_tui_framework::picker::PickerLayout> {
        if self.recovery.open() {
            bkpr_tui_framework::picker::PickerLayout::stacked(size)
        } else if self.picker_open() {
            bkpr_tui_framework::picker::PickerLayout::new(size, self.theme_picker.is_none())
        } else {
            None
        }
    }

    fn modal_geometry(&self, screen: Size) -> (Rect, Rect) {
        let max_outer_cols = screen.cols.saturating_sub(4).max(1);
        let max_outer_rows = screen.rows.saturating_sub(2).max(1);
        let rim = u16::from(max_outer_cols >= 3 && max_outer_rows >= 3);
        let max_content = Size {
            cols: max_outer_cols.saturating_sub(2 * rim),
            rows: max_outer_rows.saturating_sub(2 * rim),
            ..screen
        };
        let requested = if self.finder.is_some() {
            Some((
                screen.cols.saturating_mul(4) / 5,
                (screen.rows.saturating_mul(3) / 4).min(36),
            ))
        } else if self.theme_picker.is_some() {
            Some((64, (crate::themes::THEMES.len() as u16).saturating_add(6)))
        } else if self.recovery.open() {
            Some((100, screen.rows.saturating_sub(4).min(36)))
        } else if let Some(content) = self.chat.path_prompt_size(max_content) {
            Some((
                content.cols.saturating_add(2 * rim).min(max_outer_cols),
                content.rows.saturating_add(2 * rim).min(max_outer_rows),
            ))
        } else if let Some(height) = self.chat.editor_height(
            56.min(max_outer_cols).saturating_sub(2),
            self.options.read_only,
        ) {
            Some((56, height.min(screen.rows.saturating_sub(4).max(1))))
        } else if let Some(form) = &self.state.form {
            let content = modal_form::preferred_size(form, &self.registry, max_content);
            Some((
                content.cols.saturating_add(2 * rim).min(max_outer_cols),
                content.rows.saturating_add(2 * rim).min(max_outer_rows),
            ))
        } else {
            None
        };
        let (width, height) = requested.unwrap_or((112, screen.rows.saturating_sub(4)));
        let placement = OverlayPlacement::centered(
            screen,
            width.min(max_outer_cols),
            height.min(max_outer_rows),
        );
        let content = if self.picker_sections(placement.outer.size(screen)).is_some() {
            placement.outer
        } else {
            placement.content
        };
        (placement.outer, content)
    }
    fn cancel_path_completion(&mut self) {
        if let Some(worker) = &mut self.path_completion {
            worker.cancel();
        }
        if let Some(form) = &mut self.state.form
            && form.kind.has_directory()
        {
            form.fields.cancel_completion();
        }
    }

    fn schedule_path_completion(&mut self) -> Result<()> {
        let remote = self.socket.is_remote();
        let read_only = self.options.read_only;
        let plan = match self.state.form.as_ref() {
            Some(form)
                if form.kind.has_directory()
                    && form.pending.is_none()
                    && !form.ambiguous
                    && form.fields.directory_active()
                    && !read_only =>
            {
                if remote {
                    CompletionPlan::Remote
                } else {
                    CompletionPlan::Local {
                        query: form.fields.directory.value.clone(),
                        base: form.fields.inherited_directory().to_path_buf(),
                    }
                }
            }
            _ => CompletionPlan::Cancel,
        };
        match plan {
            CompletionPlan::Cancel => {
                self.cancel_path_completion();
                Ok(())
            }
            CompletionPlan::Remote => {
                if let Some(worker) = &mut self.path_completion {
                    worker.cancel();
                }
                if let Some(form) = &mut self.state.form {
                    form.fields.disable_completion_for_remote();
                }
                Ok(())
            }
            CompletionPlan::Local { query, base } => {
                if self.path_completion.is_none() {
                    self.path_completion = Some(crate::path_completion::Worker::new()?);
                }
                let recent = self.recent_directories.clone();
                let worker = self.path_completion.as_mut().expect("completion worker");
                let serial = worker.request(query.clone(), Some(base), recent);
                if let Some(form) = &mut self.state.form {
                    form.fields.begin_completion(serial, query);
                }
                Ok(())
            }
        }
    }

    fn poll_path_completion(&mut self) {
        let Some(worker) = &mut self.path_completion else {
            return;
        };
        let response = worker.poll();
        let closed = worker.is_closed();
        if closed {
            self.path_completion = None;
            if let Some(form) = &mut self.state.form {
                form.fields.cancel_completion();
            }
        }
        if let Some(response) = response
            && let Some(form) = &mut self.state.form
        {
            let _ = form.fields.apply_completion(response);
        }
    }

    pub(super) fn path_completion_fd(&self) -> Option<BorrowedFd<'_>> {
        self.path_completion
            .as_ref()
            .map(crate::path_completion::Worker::wake_fd)
    }

    /// What wakes the frontend while this app is the one shown.
    pub(super) fn wake_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let views = self
            .views
            .iter()
            .filter(|(pane, view)| {
                !view.retirement_requested
                    && !self.view_failures.contains_key(*pane)
                    && view.spec.visible
            })
            .map(|(_, view)| view.pump.wake.as_fd());
        let graphical = self
            .graphical_views
            .values()
            .filter_map(|graphical| graphical.view.as_ref()?.wake_fd());
        std::iter::once(self.input.wake.as_fd())
            .chain(views)
            .chain(self.chat.widget_wake_fds())
            .chain(graphical)
    }

    fn record_recent_directory(&mut self, directory: PathBuf) {
        if !directory.is_absolute() {
            return;
        }
        self.recent_directories
            .retain(|existing| existing != &directory);
        self.recent_directories.insert(0, directory);
        self.recent_directories.truncate(RECENT_DIRECTORY_LIMIT);
    }

    fn open_form(&mut self, kind: FormKind, value: String) -> Result<()> {
        if !matches!(kind, FormKind::StopSession(_)) {
            self.socket.ensure_live()?;
        }
        self.cancel_path_completion();
        let has_directory = kind.has_directory();
        let directory = if has_directory {
            let defaults = self.defaults()?;
            Some(if matches!(kind, FormKind::CreateWindow) {
                self.launch_origin()
                    .map(|pane| pane.foreground_cwd.as_ref().unwrap_or(&pane.cwd).clone())
                    .unwrap_or_else(|| defaults.cwd.clone())
            } else {
                defaults.cwd.clone()
            })
        } else {
            None
        };
        self.begin_modal();
        self.finder = None;
        self.popover.hide();
        self.retire_resize();
        self.selection_focus_lost();
        self.close_search();
        if matches!(kind, FormKind::StopSession(_)) {
            self.state.open(kind, value);
            return Ok(());
        }
        let target = self
            .state
            .current(&self.registry)
            .and_then(|workspace| match &kind {
                FormKind::CreateWindow | FormKind::RenameWorkspace | FormKind::CloseWorkspace => {
                    Some((
                        SidebarTarget::Workspace(workspace.id.clone()),
                        workspace.revision,
                    ))
                }
                FormKind::RenameWindow | FormKind::CloseWindow => {
                    self.state.current_window(&self.registry).map(|window| {
                        (
                            SidebarTarget::Window {
                                workspace: workspace.id.clone(),
                                window: window.id.clone(),
                            },
                            window.revision,
                        )
                    })
                }
                FormKind::RenamePane | FormKind::TerminatePane => {
                    self.state.focused.as_ref().map(|pane| {
                        (
                            SidebarTarget::Pane {
                                workspace: workspace.id.clone(),
                                pane: pane.clone(),
                            },
                            self.state
                                .current_window(&self.registry)
                                .map_or(0, |window| window.revision),
                        )
                    })
                }
                _ => None,
            });
        self.state.open(kind, value);
        let form = self.state.form.as_mut().unwrap();
        if let Some(directory) = directory {
            form.fields.inherit_directory(directory);
        }
        if has_directory {
            form.fields.focus_directory_for_creation();
        }
        form.target = target;
        self.schedule_path_completion()?;
        Ok(())
    }

    fn open_display_form(&mut self, managed: bool) -> Result<()> {
        anyhow::ensure!(
            !self.options.read_only,
            "read-only client cannot add displays"
        );
        let placement = GraphicalPlacement {
            session_instance_id: self
                .display_runtime
                .clone()
                .context("display attachment unavailable")?,
            workspace_id: self
                .state
                .current(&self.registry)
                .context("no owning workspace")?
                .id
                .clone(),
            window_id: self
                .state
                .current_window(&self.registry)
                .context("no owning window")?
                .id
                .clone(),
            expected_revision: self
                .state
                .current_window(&self.registry)
                .context("no owning window")?
                .revision,
            new_window: false,
            split: self.state.focused.clone().map(|pane_id| GraphicalSplit {
                pane_id,
                axis: Axis::Horizontal,
                ratio: 500,
            }),
        };
        self.open_form(
            FormKind::CreateDisplay { placement, managed },
            String::new(),
        )?;
        let fields = &mut self.state.form.as_mut().unwrap().fields;
        fields.primary_label = Some(if managed {
            "Shell command (on owning host)"
        } else {
            fields.warning = Some(&[
                "Observation only.",
                "Enable shared viewing on the RFB server.",
                "If it ignores Bkpr's shared-view request,",
                "attaching may disconnect existing viewers.",
            ]);
            "Absolute RFB Unix socket on owning host"
        });
        Ok(())
    }
    fn apply_registry_update(&mut self, update: RegistryUpdate, selected: bool) {
        let selection = update.gui_selection.filter(|hint| {
            selected
                && !self.backgrounded
                && !self.options.read_only
                && self.colors.graphics.supported()
                && self.application_has_focus()
                && !self.state.prefix
                && self.role_prompt().is_none()
                && self.overlays.keyboard_owner().is_none()
                && self.state.workspace.as_ref() == Some(&hint.workspace_id)
                && self.state.focused.as_ref() == Some(&hint.from_pane)
                && match &hint.from_view {
                    Some(id) => self.views.get(&hint.from_pane).is_some_and(|view| {
                        view.view == *id
                            && view.spec.input
                            && view.spec.visible
                            && !view.retirement_requested
                    }),
                    None => self.registry.graphical_panes.iter().any(|pane| {
                        pane.id == hint.from_pane
                            && pane.managed
                            && Some(&pane.window_id) == self.state.window.as_ref()
                    }),
                }
                && update
                    .registry
                    .workspaces
                    .iter()
                    .find(|ws| ws.id == hint.workspace_id)
                    .and_then(|ws| ws.windows.iter().find(|win| win.id == hint.window_id))
                    .is_some_and(|win| {
                        crate::controller::contains_leaf(win.layout.as_ref(), &hint.pane_id)
                    })
        });
        self.adopt_registry(update.registry);
        if let Some(hint) = selection {
            if self.state.window.as_ref() != Some(&hint.window_id) {
                self.switch_window(hint.window_id);
            }
            self.focus(hint.pane_id);
            self.activate_layout();
        }
        self.state.reconcile(&self.registry);
        self.sync_chat();
        self.present_harness_hints(selected);
    }

    pub(super) fn present_harness_hints(&mut self, selected: bool) {
        let hints = self
            .registry
            .panes
            .iter()
            .filter_map(harness_hint::for_pane)
            .collect::<Vec<_>>();
        let live = hints
            .iter()
            .map(|hint| hint.key.clone())
            .collect::<HashSet<_>>();
        {
            let mut seen = self.harness_hints.lock().unwrap();
            seen.reconcile(&live);
            let mut toasts = self.toasts.lock().unwrap();
            self.hint_cards.retain(|card| {
                if toasts.card_visibility(card.id).is_none() {
                    return false;
                }
                if !live.contains(&card.key) {
                    toasts.dismiss(card.id);
                    return false;
                }
                true
            });
            for hint in &hints {
                let Some(card) = self.hint_cards.iter_mut().find(|card| card.key == hint.key)
                else {
                    continue;
                };
                let message = hint.message();
                let compact = hint.compact_message();
                if (card.message != message || card.compact != compact)
                    && toasts.update_text(card.id, &message, Some(&compact))
                {
                    card.message = message;
                    card.compact = compact;
                }
            }
            if !selected || self.backgrounded {
                return;
            }
            let now = Instant::now();
            for hint in hints {
                if seen.contains(&hint.key)
                    || self.hint_cards.iter().any(|card| card.key == hint.key)
                {
                    continue;
                }
                if !toasts.has_capacity() {
                    break;
                }
                let message = hint.message();
                let compact = hint.compact_message();
                let id =
                    toasts.push_with_fallback(&message, &compact, now, harness_hint::HINT_LIFETIME);
                self.hint_cards.push(HintCard {
                    id,
                    key: hint.key,
                    message,
                    compact,
                    presented: false,
                });
            }
        }
    }

    /// Promote hint cards only after the framework positions them with complete guidance.
    pub(super) fn settle_harness_hints(&mut self) {
        if self.hint_cards.is_empty() {
            return;
        }
        let mut seen = self.harness_hints.lock().unwrap();
        let toasts = self.toasts.lock().unwrap();
        self.hint_cards
            .retain_mut(|card| match toasts.card_visibility(card.id) {
                Some(true) => {
                    if !card.presented {
                        seen.mark_presented(card.key.clone());
                        card.presented = true;
                    }
                    true
                }
                Some(false) => true,
                None => false,
            });
    }

    /// Record explicit dismissal even if the card was clipped, queued or never presented.
    pub(super) fn dismiss_harness_hint(&mut self, id: toast::ToastId) {
        if let Some(index) = self.hint_cards.iter().position(|card| card.id == id) {
            let card = self.hint_cards.remove(index);
            self.harness_hints.lock().unwrap().mark_presented(card.key);
        }
    }

    /// Withdraw hints that never reached a complete visible presentation before backgrounding.
    pub(super) fn withdraw_pending_harness_hints(&mut self) {
        self.settle_harness_hints();
        let mut toasts = self.toasts.lock().unwrap();
        self.hint_cards.retain(|card| {
            if card.presented {
                return true;
            }
            toasts.dismiss(card.id);
            false
        });
    }

    /// Withdraw every hint card belonging to a retiring attachment, including presented cards.
    pub(super) fn withdraw_all_harness_hints(&mut self) {
        if self.hint_cards.is_empty() {
            return;
        }
        let mut toasts = self.toasts.lock().unwrap();
        for card in self.hint_cards.drain(..) {
            toasts.dismiss(card.id);
        }
    }

    fn focus(&mut self, pane: String) {
        self.select_pane(pane);
        self.select_current_lease();
    }

    fn select_pane(&mut self, pane: String) {
        if self.state.focused.as_ref() != Some(&pane) {
            self.retire_resize();
            self.close_search();
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.presentation_epoch = self.presentation_epoch.wrapping_add(1);
        self.state.focus(pane);
        self.sync_chat();
    }
    fn switch(&mut self, workspace: String) {
        if self.state.workspace.as_ref() != Some(&workspace) {
            self.retire_resize();
            self.close_search();
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.presentation_epoch = self.presentation_epoch.wrapping_add(1);
        self.state.switch(workspace, &self.registry);
        self.activate_layout();
        self.sync_chat();
    }
    fn switch_window(&mut self, window: String) {
        if self.state.window.as_ref() != Some(&window) {
            self.retire_resize();
            self.close_search();
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.presentation_epoch = self.presentation_epoch.wrapping_add(1);
        self.state.switch_window(window, &self.registry);
        self.activate_layout();
        self.sync_chat();
    }
    /// The current workspace's chat pane while it is composed on screen.
    fn presented_chat(&self) -> Option<&ChatPaneInfo> {
        self.selected_chat().filter(|_| !self.chat_collapsed)
    }
    /// Record the room that the composed `rects` leave for the selected chat
    /// pane. A split too small to divide only shows its first half.
    fn observe_chat_geometry(&mut self, rects: &[(String, Rect)]) {
        let content = self.selected_chat().and_then(|pane| {
            rects
                .iter()
                .find(|(id, _)| *id == pane.id)
                .map(|(_, outer)| self.chat_content(*outer))
                .filter(|content| content.width != 0 && content.height != 0)
        });
        let collapsed = content.is_none() && self.selected_chat().is_some();
        if let Some(content) = content {
            self.chat.observe_rows(content.height);
        }
        if collapsed != self.chat_collapsed {
            self.chat_collapsed = collapsed;
            self.presentation_epoch = self.presentation_epoch.wrapping_add(1);
        }
        self.sync_chat();
    }
    /// The chat pane selected by the current window or zoom, whatever its size.
    fn selected_chat(&self) -> Option<&ChatPaneInfo> {
        let workspace = self.state.workspace.as_ref()?;
        let pane = crate::controller::chat_pane(&self.registry, workspace)?;
        match self.state.zoom_pane() {
            Some(zoomed) => zoomed == pane.id,
            None => crate::controller::contains_leaf(
                self.state.current_window(&self.registry)?.layout.as_ref(),
                &pane.id,
            ),
        }
        .then_some(pane)
    }
    /// The presented chat is the focused pane and receives application input.
    fn chat_active(&self) -> bool {
        self.chat.visible()
            && self.presented_chat().is_some_and(|pane| {
                self.state.focused.as_ref() == Some(&pane.id)
                    && self.chat.workspace() == Some(pane.workspace_id.as_str())
            })
    }
    fn is_chat_pane(&self, pane: &str) -> bool {
        self.registry.chat_panes.iter().any(|chat| chat.id == pane)
    }
    /// Follow the selected layout. Drafts and channel selection outlive the view.
    fn sync_chat(&mut self) {
        let workspace = self.presented_chat().map(|pane| pane.workspace_id.clone());
        match workspace {
            Some(workspace) => {
                if self.chat.workspace() != Some(workspace.as_str()) {
                    self.chat.open(workspace);
                }
                if !self.chat_active() {
                    self.chat.dismiss_transients();
                }
            }
            // An open dialog covers the panes and still owns its input. A jump
            // finishes loading, so the message is there once the chat has room.
            None if self.chat_collapsed
                && (self.chat.dialog_open()
                    || self.chat.jumping()
                        && self.selected_chat().is_some_and(|pane| {
                            self.chat.workspace() == Some(pane.workspace_id.as_str())
                        })) => {}
            None => self.chat.close(),
        }
    }
    /// Adopt a daemon snapshot. A read-only client keeps its own view of each
    /// chat, so a reader stays in the chat when it is closed or reopened.
    fn adopt_registry(&mut self, mut registry: RegistrySnapshot) {
        let mut reading = None;
        if self.options.read_only {
            crate::local_chat::project(&mut registry);
            reading = self
                .selected_chat()
                .filter(|pane| self.state.focused.as_ref() == Some(&pane.id))
                .cloned();
        }
        self.observe_resize(&registry);
        self.registry = registry;
        if let Some(previous) = reading
            && let Some(pane) =
                crate::controller::chat_pane(&self.registry, &previous.workspace_id).cloned()
            && (&pane.id, &pane.window_id) != (&previous.id, &previous.window_id)
        {
            self.state.switch_window(pane.window_id, &self.registry);
            self.state.focus(pane.id);
        }
    }
    /// Focus the workspace's chat pane, reopening it first when it isn't displayed.
    fn open_chat(&mut self, workspace: String, jump: Option<chat::Jump>) -> Result<()> {
        self.popover.hide();
        let displayed = crate::controller::chat_pane(&self.registry, &workspace)
            .and_then(|pane| crate::controller::owned_pane(&self.registry, &pane.id))
            .filter(|owned| owned.displayed)
            .map(|owned| (owned.window.to_owned(), owned.leaf));
        if let Some((window, leaf)) = displayed {
            if self.state.workspace.as_ref() != Some(&workspace) {
                self.switch(workspace);
            }
            if self.state.window.as_ref() != Some(&window) {
                self.switch_window(window);
            }
            self.focus(leaf.pane_id().context("chat pane has no identity")?.into());
            if let Some(jump) = jump {
                self.chat.jump(jump);
            }
            return Ok(());
        }
        self.place_chat(workspace, ChatPlacement::Current, jump)
    }
    /// Bring the chat beside the focused pane, or give a focused chat its own window.
    fn move_chat(&mut self) -> Result<()> {
        let workspace = self
            .state
            .current(&self.registry)
            .context("no workspace")?
            .id
            .clone();
        let window = self
            .state
            .current_window(&self.registry)
            .context("no window")?;
        let focused = self.state.focused.clone().context("no focused pane")?;
        let placement = if self.is_chat_pane(&focused) {
            if matches!(window.layout, Some(LayoutNode::Chat { .. })) {
                self.notify("The chat already has its own window.".into());
                return Ok(());
            }
            ChatPlacement::Window
        } else {
            ChatPlacement::Beside {
                window_id: window.id.clone(),
                expected_revision: window.revision,
                split: GraphicalSplit {
                    pane_id: focused,
                    axis: Axis::Horizontal,
                    ratio: 500,
                },
            }
        };
        self.place_chat(workspace, placement, None)
    }
    fn place_chat(
        &mut self,
        workspace_id: String,
        placement: ChatPlacement,
        jump: Option<chat::Jump>,
    ) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot move the workspace chat");
        }
        self.retire_resize();
        self.selection_focus_lost();
        self.close_search();
        let key = format!("manage:workspace:{workspace_id}");
        self.operation(Operation::ChatOpen {
            workspace_id,
            placement,
        })?;
        if let Some(intent) = self.management.get_mut(&key) {
            intent.jump = jump;
        }
        Ok(())
    }

    fn submit_chat(&mut self, kind: chat::JobKind, job: chat::Job) {
        let key = self.chat.track(kind);
        let endpoint = self.socket.clone();
        let upload = matches!(job, chat::Job::Upload(_));
        let wake = upload.then(|| self.jobs.progress_wake());
        let run = move || {
            Ok(Background::Chat(Box::new(job.run(&endpoint, || {
                if let Some(wake) = &wake {
                    wake();
                }
            }))))
        };
        let admitted = if upload {
            self.jobs.submit_upload(key.clone(), run)
        } else {
            self.jobs.submit(key.clone(), run)
        };
        if let Err(error) = admitted {
            self.complete_chat(&key, Err(error));
        }
    }

    fn complete_chat(&mut self, key: &str, result: Result<chat::Completion>) {
        self.chat.redraw();
        match self.chat.complete(key, result) {
            Some(chat::Feedback::Toast(message)) => self.notify(message),
            Some(chat::Feedback::Failure {
                summary,
                error,
                unknown_summary,
            }) => {
                self.report_details(
                    &summary,
                    &diagnostics::technical(format_args!("{error:#}")),
                    diagnostics::Outcome::from_error(&error),
                    unknown_summary,
                );
            }
            None => {}
        }
    }

    fn schedule_chat(&mut self) {
        if !self.jobs.is_full()
            && let Some((kind, job)) = self.chat.next_job(self.options.read_only)
        {
            self.submit_chat(kind, job);
        }
    }

    fn chat_effect(&mut self, effect: chat::Effect) {
        match effect {
            chat::Effect::None => {}
            chat::Effect::Notify(message) => self.notify(message.into()),
            chat::Effect::Submit(kind, job) => self.submit_chat(kind, job),
            chat::Effect::MaximizeWidget(key) => self.maximize_widget(key),
        }
    }

    fn maximize_widget(&mut self, key: inline_widget::Key) {
        if self.chat.widgets().maximize(key) {
            self.retire_display_inspection();
            self.image_viewer = Some(image_viewer::ImageViewer::live("Widget".into()));
            self.chat.redraw();
        }
    }

    fn close_image_viewer(&mut self) -> Result<()> {
        self.image_viewer = None;
        self.overlays.remove("ui:image-viewer");
        self.chat.widgets().restore();
        self.chat.redraw();
        self.notify_focus()
    }

    /// Keep a maximized widget and the viewer around it together.
    fn sync_widget_viewer(&mut self, size: Size) -> Result<()> {
        let live = self
            .image_viewer
            .as_ref()
            .is_some_and(|viewer| viewer.is_live());
        let content = image_viewer::ImageViewer::content(size).size(size);
        if live != self.chat.widgets().maximized().is_some() {
            self.close_image_viewer()?;
        } else if live && self.chat.widgets().resize_maximized(content) {
            self.chat.redraw();
        }
        Ok(())
    }

    fn select_current_lease(&mut self) {
        if self.host_focused
            && let Some(pane) = &self.state.focused
        {
            self.lease_pending.insert(pane.clone());
        }
        self.request_pane_focus();
    }

    fn request_pane_focus(&mut self) {
        if self.options.read_only {
            return;
        }
        match (&mut self.focus_intent, &self.state.focused) {
            (Some(current), Some(pane)) if current.pane == *pane => {}
            (_, pane) => {
                self.focus_intent = pane.clone().map(|pane| FocusIntent {
                    pane,
                    pending: false,
                });
            }
        }
    }

    fn activate_layout(&mut self) {
        self.layout_activation_pending = Some(self.selection_epoch);
    }
    fn manage(
        &mut self,
        command: management::Command,
        selection: Option<management::Selection>,
    ) -> Result<()> {
        self.socket.ensure_live()?;
        let changes_selection = selection.is_some()
            || matches!(
                &command,
                management::Command::Spawn { .. }
                    | management::Command::Create { .. }
                    | management::Command::CreateWindow { .. }
                    | management::Command::Reopen { .. }
                    | management::Command::Single(
                        Operation::GraphicalAttach { .. }
                            | Operation::GraphicalLaunch { .. }
                            | Operation::ChatOpen { .. }
                    )
            );
        let scope = match &command {
            management::Command::Spawn { window, .. } => format!("window:{}", window.id),
            management::Command::Reopen { window_id, .. } => format!("window:{window_id}"),
            management::Command::Create { .. } => "create".into(),
            management::Command::CreateWindow { workspace_id, .. } => {
                format!("workspace:{workspace_id}")
            }
            management::Command::Single(operation) => match operation {
                Operation::WorkspaceRename { workspace_id, .. }
                | Operation::WorkspaceClose { workspace_id, .. }
                | Operation::ChatOpen { workspace_id, .. } => {
                    format!("workspace:{workspace_id}")
                }
                Operation::WindowRename { window_id, .. }
                | Operation::WindowClose { window_id, .. }
                | Operation::LayoutUpdate { window_id, .. } => format!("window:{window_id}"),
                Operation::PaneRename { pane_id, .. } | Operation::PaneTerminate { pane_id } => {
                    format!("pane:{pane_id}")
                }
                Operation::GraphicalAttach {
                    spec: GraphicalAttachSpec { placement, .. },
                }
                | Operation::GraphicalLaunch {
                    spec: GraphicalLaunchSpec { placement, .. },
                } => {
                    format!("window:{}", placement.window_id)
                }
                _ => bail!("unsupported interactive management operation"),
            },
        };
        let created_directory = match &command {
            management::Command::Create { spec, .. }
            | management::Command::CreateWindow { spec, .. } => Some(spec.cwd.clone()),
            management::Command::Single(Operation::GraphicalLaunch { spec, .. }) => {
                Some(spec.cwd.clone())
            }
            _ => None,
        };
        let closing_in = matches!(
            &command,
            management::Command::Single(
                Operation::PaneTerminate { .. } | Operation::WindowClose { .. }
            )
        )
        .then(|| Some((self.state.window.clone()?, self.state.focused.clone())))
        .flatten();
        let key = format!("manage:{scope}");
        let socket = self.socket.to_owned();
        self.jobs.submit(key.clone(), move || {
            management::execute(&socket, command).map(Background::Management)
        })?;
        if changes_selection {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
        }
        self.management.insert(
            key.clone(),
            ManagementIntent {
                epoch: self.selection_epoch,
                selection,
                created_directory,
                closing_in,
                jump: None,
            },
        );
        if let Some(form) = &mut self.state.form {
            form.pending = Some(key.clone());
            form.error = None;
            form.fields.cancel_completion();
        }
        if let Some(worker) = &mut self.path_completion {
            worker.cancel();
        }
        Ok(())
    }
    fn operation(&mut self, operation: Operation) -> Result<()> {
        self.manage(management::Command::Single(operation), None)
    }
    fn refresh_popup_ci(&mut self) {
        if self.options.read_only {
            return;
        }
        let refresh = self.popover.refresh_at(&self.tree.lock().unwrap());
        if let Some((owner, target)) = refresh {
            self.session_action = Some(SessionAction::CiRefresh { owner, target });
        }
    }
    pub(super) fn ci_refresh_endpoint(
        &self,
        target: &bkpr_protocol::CiRefreshTarget,
    ) -> Option<Endpoint> {
        if self.options.read_only {
            return None;
        }
        let project = self
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == target.pane_id)?
            .project
            .as_ref()?;
        crate::ci::matches_target(project, target).then(|| self.socket.to_owned())
    }
    pub(super) fn queue_ci_refresh(
        &mut self,
        owner: TreeOwner,
        target: bkpr_protocol::CiRefreshTarget,
        socket: Endpoint,
    ) -> Result<()> {
        let key = format!(
            "ci-refresh:{}:{}:{}",
            owner.slot, owner.generation, target.pane_id
        );
        self.jobs.submit(key, move || {
            let result = socket
                .checked(Operation::CiRefresh {
                    target: target.clone(),
                })
                .map(|_| ());
            Ok(Background::CiRefresh {
                owner,
                target,
                result,
            })
        })
    }
    fn accept_management(
        &mut self,
        result: management::Completion,
        intent: Option<ManagementIntent>,
    ) {
        if let Some(directory) = intent
            .as_ref()
            .and_then(|intent| intent.created_directory.clone())
        {
            self.record_recent_directory(directory);
        }
        if result.registry.revision >= self.registry.revision {
            self.adopt_registry(result.registry);
            self.state.reconcile(&self.registry);
        }
        // Our own close brought another pane forward, like navigating to it.
        if let Some(intent) = &intent
            && intent.epoch == self.selection_epoch
            && let Some((window, pane)) = &intent.closing_in
            && (self.state.window.as_ref() != Some(window) || self.state.focused != *pane)
        {
            self.activate_layout();
        }
        if let Some(intent) = intent
            && intent.epoch == self.selection_epoch
            && self.state.form.is_none()
            && let Some(selection) = intent.selection.or(result.selection)
            && let Some(workspace) = self
                .registry
                .workspaces
                .iter()
                .find(|workspace| workspace.id == selection.workspace)
        {
            let mut projected = Vec::new();
            let window = workspace
                .windows
                .iter()
                .find(|window| window.id == selection.window);
            leaves(
                window.and_then(|window| window.layout.as_ref()),
                &mut projected,
            );
            if projected.contains(&selection.pane)
                && crate::controller::owned_pane(&self.registry, &selection.pane).is_some_and(
                    |owned| {
                        owned.workspace == selection.workspace && owned.window == selection.window
                    },
                )
            {
                self.state.switch(selection.workspace, &self.registry);
                self.state.switch_window(selection.window, &self.registry);
                self.state.focus(selection.pane);
                self.state.reconcile(&self.registry);
                self.sync_chat();
                if let Some(jump) = intent.jump {
                    self.chat.jump(jump);
                }
            }
        }
        self.sync_chat();
    }
    fn complete_background(&mut self) -> Result<()> {
        for completion in self.jobs.latest()? {
            if completion.key.starts_with("chat:") {
                let result = completion.result.and_then(|value| match value {
                    Background::Chat(result) => *result,
                    _ => bail!("chat job returned an unrelated completion"),
                });
                self.complete_chat(&completion.key, result);
                continue;
            }
            if completion.key.starts_with(composer_paste::JOB_PREFIX) {
                self.complete_composer_paste(completion);
                continue;
            }
            if completion.key.starts_with("roles:") {
                self.complete_roles(completion);
                continue;
            }
            if completion.key == inline_widget::REPORT {
                continue;
            }
            if completion.key.starts_with("recovery:") {
                self.complete_recovery(completion);
                continue;
            }
            if self.owns_resize_job(&completion.key) {
                let result = completion.result.and_then(|background| match background {
                    Background::Resize(result) => Ok(result),
                    _ => bail!("resize job returned an unrelated completion"),
                });
                self.complete_resize(result);
                continue;
            }
            let intent = self.management.remove(&completion.key);
            let form_pending = self
                .state
                .form
                .as_ref()
                .is_some_and(|form| form.pending.as_deref() == Some(completion.key.as_str()));
            match completion.result {
                Ok(Background::CiRefresh {
                    owner,
                    target,
                    result,
                }) => {
                    let known = !result.as_ref().is_err_and(transport::outcome_unknown);
                    self.popover.refresh_receipt(owner, &target, known);
                    if let Err(error) = result {
                        self.report_failure("Couldn't refresh CI status.", &error);
                    }
                }
                Ok(Background::Management(result)) => {
                    if form_pending {
                        self.cancel_path_completion();
                        self.state.form = None;
                        if result.selection.is_some() && !self.backgrounded {
                            let owner = self
                                .tree
                                .lock()
                                .unwrap()
                                .cursor
                                .as_ref()
                                .map(|target| target.owner);
                            if owner.is_none_or(|owner| owner == self.tree_owner()) {
                                self.leave_sidebar();
                            }
                        }
                    }
                    self.accept_management(result, intent);
                    self.notify(format!("{} completed", completion.key));
                }
                Ok(Background::DisplayControl(result)) => {
                    if let Err(error) = self.complete_display_control(*result, form_pending) {
                        self.report_failure("Couldn't update display control.", &error);
                    }
                }
                Ok(Background::Resize(_)) => bail!("resize completion lost its captured intent"),
                Ok(Background::SessionStop(_)) => {
                    bail!("session stop receipt escaped its coordinator")
                }
                Ok(Background::Recovery(_)) => bail!("recovery receipt escaped its owner"),
                Ok(Background::Chat(_)) => bail!("chat receipt escaped its owner"),
                Ok(Background::ComposerPaste(_) | Background::ComposerPastePaths(_)) => {
                    bail!("clipboard receipt escaped its owner")
                }
                Ok(Background::Role(_)) => bail!("role receipt escaped its owner"),
                Ok(Background::WidgetPrograms(_) | Background::WidgetReport) => {
                    bail!("widget receipt escaped its owner")
                }
                Ok(Background::Attached { pane, attached }) => {
                    if self.views.contains_key(&pane) || attached.retirement_requested {
                        self.retiring_candidates.push(RetiringCandidate {
                            pane,
                            attached: *attached,
                        });
                    } else {
                        self.views.insert(pane, *attached);
                    }
                }
                Err(error) => {
                    let error = error.context(format!("background job {}", completion.key));
                    let summary = if completion.key.starts_with("attach:") {
                        "Couldn't load this pane."
                    } else if error.is::<management::ChatUnsupported>() {
                        "Couldn't open the chat. An older bkprd needs `bkpr daemon restart`."
                    } else {
                        "Couldn't complete the operation."
                    };
                    let diagnostic = self.report_failure(summary, &error);
                    if form_pending && let Some(form) = &mut self.state.form {
                        form.pending = None;
                        form.ambiguous = transport::outcome_unknown(&error);
                        form.error = Some(if form.ambiguous {
                            "The operation's result couldn't be confirmed. Open diagnostics before trying again.".into()
                        } else {
                            summary.into()
                        });
                    }
                    if form_pending
                        && self
                            .state
                            .form
                            .as_ref()
                            .is_some_and(|form| form.kind.has_directory())
                    {
                        self.schedule_path_completion()?;
                    }
                    if let Some(pane) = completion.key.strip_prefix("attach:") {
                        self.retire_pane_feedback(pane);
                        self.view_failures.insert(
                            pane.to_owned(),
                            ViewFailure {
                                summary: summary.into(),
                                diagnostic,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }
    fn record_input_failure(&mut self, failure: updates::InputFailure) {
        let lane = failure.lane.index();
        if let Some(previous) = self
            .input_failures
            .get_mut(&failure.pane_id)
            .and_then(|lanes| lanes[lane].as_mut())
            && previous.id == failure.id
        {
            *previous = failure;
            return;
        }
        let outcome = if failure.unknown_outcome {
            diagnostics::Outcome::Unknown
        } else if !failure.stopped {
            diagnostics::Outcome::NotDispatched
        } else {
            diagnostics::Outcome::NotApplicable
        };
        let summary = match failure.lane {
            updates::InputLane::Clipboard => "Clipboard access stopped for this pane.",
            _ if failure.stopped => "Input stopped for this pane.",
            _ => "This input wasn't accepted.",
        };
        self.report_details(
            summary,
            &diagnostics::technical(format_args!("{failure}")),
            outcome,
            None,
        );
        let slot = &mut self
            .input_failures
            .entry(failure.pane_id.clone())
            .or_default()[lane];
        if slot.as_ref().is_none_or(|previous| {
            !previous.stopped
                || (failure.stopped
                    && previous.operation == failure.operation
                    && previous.view_id == failure.view_id)
        }) {
            *slot = Some(failure);
        }
    }
    fn scope_input_result(&mut self, result: Result<()>) -> Result<()> {
        match result {
            Err(error) => {
                if let Some(rejected) = error.downcast_ref::<updates::InputRejected>() {
                    self.record_input_failure(rejected.0.clone());
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Ok(()) => Ok(()),
        }
    }
    fn queue_control(&mut self, pane: &str, request: PaneRequest) -> Result<bool> {
        match self.enqueue(pane, request) {
            Ok(()) => Ok(true),
            Err(error) => {
                if error
                    .downcast_ref::<updates::InputRejected>()
                    .is_some_and(|rejected| rejected.0.capacity)
                {
                    return Ok(false);
                }
                self.scope_input_result(Err(error))?;
                Ok(false)
            }
        }
    }
    fn sync_pane_colors(&mut self) -> Result<()> {
        let committed = self.committed_theme();
        let preset = committed.supported_preset(self.colors.truecolor);
        let theme = if preset.is_some() {
            committed
        } else {
            ThemeId::Terminal
        };
        let foreground = preset
            .map(|preset| preset.foreground)
            .or(self.colors.foreground);
        let background = preset
            .map(|preset| preset.background)
            .or(self.colors.background);
        let revision = self.colors.revision;
        let mut pending = Vec::new();
        for (pane, view) in &mut self.views {
            let owns_size = view.restore == RestorePhase::Active
                && view.spec.visible
                && !view.retirement_requested
                && view
                    .metadata
                    .size_owner
                    .as_ref()
                    .is_some_and(|owner| owner.view_id == view.view);
            if !owns_size {
                view.queued_colors = None;
            } else if (foreground.is_some() && background.is_some()
                || view.metadata.color_overrides.is_some())
                && view.queued_colors != Some((revision, theme, view.metadata.lease_generation))
            {
                let lease = view.metadata.lease_generation;
                let needs_base = view
                    .queued_colors
                    .is_none_or(|(previous, _, previous_lease)| {
                        previous != revision || previous_lease != lease
                    });
                pending.push((pane.clone(), view.view.clone(), lease, needs_base));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let refresh_base = pending.iter().any(|(_, _, _, needs_base)| *needs_base);
        let palette: Option<[[u8; 3]; 256]> = (refresh_base && self.colors.palette.len() == 256)
            .then(|| std::array::from_fn(|index| self.colors.palette[&index]));
        let observed_ansi = if refresh_base && palette.is_none() {
            crate::themes::observed_ansi(&self.colors)
        } else {
            None
        };
        let ansi = preset.map(|preset| preset.ansi);
        for (pane, view_id, lease, needs_base) in pending {
            if self.queue_control(
                &pane,
                PaneRequest::Colors {
                    view_id,
                    foreground,
                    background,
                    cursor: self.colors.cursor,
                    palette: if needs_base {
                        palette.as_ref().map(|colors| colors.to_vec())
                    } else {
                        None
                    },
                    ansi,
                    observed_ansi: if needs_base { observed_ansi } else { None },
                },
            )? {
                self.views.get_mut(&pane).unwrap().queued_colors = Some((revision, theme, lease));
            }
        }
        Ok(())
    }
    fn input_enabled(&self, pane: &str) -> bool {
        !self.view_failures.contains_key(pane)
            && self
                .views
                .get(pane)
                .is_none_or(|view| !view.retirement_requested && view.spec.visible)
            && self.input_failures.get(pane).is_none_or(|failures| {
                [0, 2].into_iter().all(|index| {
                    failures[index]
                        .as_ref()
                        .is_none_or(|failure| !failure.stopped)
                })
            })
    }
    fn poll_views(&mut self) {
        let mut failed = Vec::new();
        for (pane, view) in &mut self.views {
            if self.view_failures.contains_key(pane) || !view.spec.visible {
                continue;
            }
            let result = view.pump.latest().and_then(|snapshot| {
                if let Some(snapshot) = snapshot {
                    view.apply_snapshot(snapshot)?;
                }
                Ok(())
            });
            if let Err(error) = result {
                failed.push((pane.clone(), view.view.clone(), error));
                view.frame = None;
                view.images.clear();
            }
        }
        for (pane, view, error) in failed {
            let error = error.context(format!("pane {pane} view {view} poll failed"));
            self.fail_view(pane, "The pane's display connection stopped.", &error);
        }
        self.observe_recovery_bindings();
    }

    fn poll_graphical_views(&mut self, transports: &mut Vec<PreparedTransport>) {
        let mut failed = Vec::new();
        let mut sizing_failed = Vec::new();
        for (pane, graphical) in &mut self.graphical_views {
            let Some(view) = graphical.view.as_mut() else {
                continue;
            };
            match view.poll(transports) {
                Ok(graphical_view::Poll::Updated) => {}
                Ok(graphical_view::Poll::SizingFailed(error)) => sizing_failed.push(error),
                Err(error) => failed.push((pane.clone(), error)),
            }
        }
        for error in sizing_failed {
            self.report_failure(
                "Native display sizing stopped; fitting the source locally.",
                &error,
            );
        }
        for (pane, error) in failed {
            self.fail_view(pane, "The graphical display connection stopped.", &error);
        }
    }

    fn graphical_scene(&self, pane: &str) -> Option<&pixel_view::View> {
        self.graphical_views.get(pane)?.view.as_ref()?.scene()
    }

    fn barrier_target(&self) -> Option<(&str, &str)> {
        self.consent
            .as_ref()
            .filter(|consent| consent.state.paste && (consent.state.sent || consent.state.allowed))
            .map(|consent| (consent.pane.as_str(), consent.view.as_str()))
            .or_else(|| {
                self.paste_offer
                    .as_ref()
                    .and(self.paste_target.as_ref())
                    .map(|(pane, view)| (pane.as_str(), view.as_str()))
            })
    }
    fn pointer_origin(
        &self,
        pane: &str,
        view: &str,
        event: MouseEvent,
    ) -> Option<Arc<PointerOrigin>> {
        if !matches!(
            event.button,
            MouseButton::Left | MouseButton::Middle | MouseButton::Right
        ) {
            return None;
        }
        self.pressed_pointers
            .borrow()
            .iter()
            .find(|pressed| {
                pressed.origin.pane == pane
                    && pressed.origin.view == view
                    && pressed.event.button == event.button
            })
            .map(|pressed| pressed.origin.clone())
            .or_else(|| {
                (event.action == MouseAction::Press).then(|| {
                    Arc::new(PointerOrigin {
                        pane: pane.into(),
                        view: view.into(),
                    })
                })
            })
    }
    fn record_pointer(&self, origin: Arc<PointerOrigin>, event: MouseEvent) {
        let mut pointers = self.pressed_pointers.borrow_mut();
        let found = pointers.iter().position(|pressed| {
            pressed.origin.pane == origin.pane
                && pressed.origin.view == origin.view
                && pressed.event.button == event.button
        });
        if event.action == MouseAction::Release {
            if let Some(index) = found {
                pointers.swap_remove(index);
            }
        } else if let Some(index) = found {
            pointers[index].event = event;
            pointers[index].admitted = true;
        } else if event.action == MouseAction::Press {
            pointers.push(PressedPointer {
                origin,
                event,
                admitted: true,
                release: None,
            });
        }
    }
    fn escrow_pointer_release(&self, pane: &str, view: &str, event: MouseEvent) {
        let mut pointers = self.pressed_pointers.borrow_mut();
        let release = Operation::Pane {
            pane_id: pane.into(),
            request: PaneRequest::Mouse {
                view_id: view.into(),
                event,
            },
        };
        if let Some(pressed) = pointers.iter_mut().find(|pressed| {
            pressed.origin.pane == pane
                && pressed.origin.view == view
                && pressed.event.button == event.button
        }) {
            pressed.release = Some(release);
        } else {
            // The press was accepted into the enhanced-paste suffix but has
            // not reached its native lane. Wait for record_pointer(Press).
            pointers.push(PressedPointer {
                origin: Arc::new(PointerOrigin {
                    pane: pane.into(),
                    view: view.into(),
                }),
                event,
                admitted: false,
                release: Some(release),
            });
        }
    }
    fn dispatch_reserved(&self, reserved: updates::ReservedInput) -> Result<()> {
        let pointer = reserved.mouse().and_then(|(pane, view, event)| {
            self.pointer_origin(pane, view, event)
                .map(|origin| (origin, event))
        });
        self.input.send_reserved(reserved)?;
        if let Some((origin, event)) = pointer {
            self.record_pointer(origin, event);
        }
        Ok(())
    }
    fn cancel_pointer(&mut self, pane: &str, view: &str) {
        self.cancel_selection(pane, view);
        if matches!(&self.pointer_capture, Some(PointerCapture::Pane(origin))
            if origin.pane == pane && origin.view == view)
        {
            self.pointer_capture = Some(PointerCapture::Ui);
        }
        for pressed in self
            .pressed_pointers
            .borrow_mut()
            .iter_mut()
            .filter(|pressed| pressed.origin.pane == pane && pressed.origin.view == view)
        {
            if pressed.release.is_none() {
                pressed.release = Some(pressed.release_operation());
            }
        }
    }
    fn flush_pointer_releases(&self) -> Result<()> {
        let mut result = Ok(());
        let barrier = self.barrier_target();
        let mut pointers = self.pressed_pointers.borrow_mut();
        let mut index = 0;
        while index < pointers.len() {
            if self
                .registry
                .panes
                .iter()
                .find(|pane| pane.id == pointers[index].origin.pane)
                .is_none_or(|pane| pane.status != PaneStatus::Running)
            {
                pointers.swap_remove(index);
                continue;
            }
            if !pointers[index].admitted
                || pointers[index].release.is_none()
                || barrier.is_some_and(|(pane, view)| {
                    pointers[index].origin.pane == pane && pointers[index].origin.view == view
                })
            {
                index += 1;
                continue;
            }
            match self
                .input
                .send_owned_operation(&mut pointers[index].release)
            {
                Ok(()) => {
                    pointers.swap_remove(index);
                }
                Err(error) => {
                    // An immediate dispatcher error is local non-admission;
                    // asynchronous native errors are reported by InputPump.
                    if pointers[index].release.is_none() {
                        pointers[index].release = Some(pointers[index].release_operation());
                    }
                    accumulate_cleanup(&mut result, Err(error));
                    index += 1;
                }
            }
        }
        result
    }
    fn host_focus_changed(&mut self, focused: bool) -> Result<()> {
        self.host_focused = focused;
        if !focused {
            if let Some(button) = self.overlays.take_pointer_capture() {
                self.retired_overlay_button = Some(button);
                if matches!(self.pointer_capture, Some(PointerCapture::Ui)) {
                    self.pointer_capture = None;
                }
            }
            self.chat.hover_channel(None);
            let releases = self.cancel_held_keys();
            self.scope_input_result(releases)?;
            self.retire_resize();
            self.clear_resize_hover();
            self.sidebar_resize_hover = false;
            if matches!(
                self.pointer_capture,
                Some(PointerCapture::SidebarResize { .. })
            ) {
                self.pointer_capture = Some(PointerCapture::Ui);
            }
            self.selection_focus_lost();
            self.close_search();
        }
        if focused {
            self.activate_layout();
            self.request_pane_focus();
        }
        self.notify_focus()
    }
    fn cancel_held_key(&mut self, key: &str) -> Result<()> {
        if let Some(held) = self.held.get_mut(key) {
            held.pending = true;
            self.flush_key_releases()
        } else {
            Ok(())
        }
    }
    fn cancel_held_keys(&mut self) -> Result<()> {
        self.physical_display_modifiers = 0;
        for held in self.held.values_mut() {
            held.pending = true;
        }
        self.flush_key_releases()
    }
    fn flush_key_releases(&mut self) -> Result<()> {
        let mut result = Ok(());
        let mut held = std::mem::take(&mut self.held);
        held.retain(|_, held| {
            if self.execution_completed(&held.pane)
                || self
                    .views
                    .get(&held.pane)
                    .is_none_or(|view| view.view != held.view)
            {
                return false;
            }
            if !held.pending
                || self
                    .barrier_target()
                    .is_some_and(|(pane, view)| pane == held.pane && view == held.view)
            {
                return true;
            }
            match self.enqueue(
                &held.pane,
                PaneRequest::Key {
                    view_id: held.view.clone(),
                    event: held.release.clone(),
                },
            ) {
                Ok(()) => false,
                Err(error) => {
                    accumulate_cleanup(&mut result, Err(error));
                    true
                }
            }
        });
        self.held = held;
        result
    }
    fn enqueue(&self, id: &str, request: PaneRequest) -> Result<()> {
        let lane = updates::InputLane::request(&request);
        if !updates::cleanup(&request)
            && let Some(failure) = self
                .input_failures
                .get(id)
                .and_then(|failures| failures[lane.index()].as_ref())
                .filter(|failure| failure.stopped)
        {
            return Err(updates::InputRejected(failure.clone()).into());
        }
        if !updates::cleanup(&request)
            && self.held.values().any(|held| {
                held.pending
                    && held.pane == id
                    && matches!(&request,
                    PaneRequest::Key { view_id, .. }
                    | PaneRequest::Paste { view_id, .. }
                    | PaneRequest::Mouse { view_id, .. }
                    | PaneRequest::Focus { view_id, .. }
                    | PaneRequest::Scroll { view_id, .. } if view_id == &held.view)
            })
        {
            return Err(updates::InputFailure::admission(
                &Operation::Pane {
                    pane_id: id.into(),
                    request,
                },
                "previous key release is awaiting input admission",
            )
            .into());
        }
        let target = self.barrier_target();
        let ordered = match &request {
            PaneRequest::Key { view_id, .. }
            | PaneRequest::Paste { view_id, .. }
            | PaneRequest::Mouse { view_id, .. }
            | PaneRequest::Focus { view_id, .. }
            | PaneRequest::Scroll { view_id, .. } => {
                target.is_some_and(|(pane, view)| pane == id && view_id == view)
            }
            _ => false,
        };
        let operation = Operation::Pane {
            pane_id: id.into(),
            request,
        };
        if ordered {
            let mut deferred = self.deferred.borrow_mut();
            if deferred.len() >= 64 {
                return Err(updates::InputFailure::admission(
                    &operation,
                    "pane-local enhanced paste input barrier full",
                )
                .into());
            }
            deferred.push_back(self.input.reserve(operation)?);
            Ok(())
        } else {
            self.input.send(operation)
        }
    }
    fn execution_completed(&self, pane: &str) -> bool {
        self.registry
            .panes
            .iter()
            .any(|info| info.id == pane && info.status == PaneStatus::Exited)
            || self.views.get(pane).is_some_and(|attached| {
                attached.live_metadata().is_some_and(|metadata| {
                    metadata.error.is_none()
                        && matches!(metadata.lifecycle.as_str(), "exited" | "terminated")
                })
            })
    }
    fn active(&self) -> Option<(String, String)> {
        let id = self.state.focused.as_ref()?;
        if !self.input_enabled(id) || self.execution_completed(id) {
            return None;
        }
        if !self
            .registry
            .panes
            .iter()
            .any(|p| p.id == *id && p.status == PaneStatus::Running)
        {
            return None;
        }
        let attached = self.views.get(id)?;
        Some((id.clone(), attached.view.clone()))
    }
    fn spec(&self, size: Size) -> ViewSpec {
        ViewSpec {
            size,
            interactive: true,
            visible: true,
            input: !self.options.read_only,
            clipboard: !self.options.read_only && self.options.clipboard_policy != "deny",
            kitty_graphics: self.colors.graphics.supported(),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn decorate_pane_chrome(
        &self,
        graphics: &crate::chrome_graphics::ChromeGraphics,
        frame: &mut Frame,
        rects: &[(String, Rect)],
        size: Size,
        zoomed_rect: Option<Rect>,
        hovered_pane: Option<&str>,
        next_pane_graphics: &mut Vec<Rect>,
    ) {
        next_pane_graphics.clear();
        if !graphics.decorations_ready() {
            return;
        }
        let context = ChromeContext {
            size,
            state: &self.state,
            rects,
            pane_graphics: &[],
            guide_rows: 0,
            hovered_pane,
        };
        let sidebar_width = self.screen_geometry(size).0.width;
        let zoom_body = zoomed_rect.map(|rect| self.pane_content(rect));
        let pane_limits = self.pane_chrome_limits(rects, size);
        let mut used_edge = false;
        let mut used_native = false;
        let mut base_ok = true;
        for (index, (rect, _)) in context.pane_frames().enumerate() {
            let raised = Some(rect) == zoomed_rect;
            let exclusions: &[Rect] = if raised { zoom_body.as_slice() } else { &[] };
            let base = PANE_PLACEMENT_BASE + index as u32 * 128;
            let decorated = if raised {
                graphics.decorate_raised_pane(frame, rect, index, base, exclusions)
            } else {
                let edge = rect.x == sidebar_width;
                let placed = graphics.place_pane_base(
                    frame,
                    rect,
                    index,
                    base,
                    crate::chrome_graphics::PaneBase {
                        transparent_left_gutter: edge,
                        exclusions,
                        limits: pane_limits,
                    },
                );
                if placed {
                    if edge {
                        used_edge = true;
                    } else {
                        used_native = true;
                    }
                }
                placed
            };
            if !decorated {
                base_ok = false;
                break;
            }
            next_pane_graphics.push(rect);
        }
        let mut overlay_ok = base_ok;
        if base_ok {
            for chrome in [
                bkpr_tui_framework::window::PaneChrome::Focused,
                bkpr_tui_framework::window::PaneChrome::Hovered,
            ] {
                for (index, (rect, wanted)) in context.pane_frames().enumerate() {
                    if Some(rect) == zoomed_rect {
                        continue;
                    }
                    if wanted != chrome {
                        continue;
                    }
                    let content = self.pane_content(rect);
                    let base = PANE_PLACEMENT_BASE + index as u32 * 128 + 64;
                    if !graphics.place_pane_overlay(
                        frame,
                        rect,
                        index,
                        base,
                        crate::chrome_graphics::PaneOverlay {
                            chrome,
                            exclusions: std::slice::from_ref(&content),
                            limits: pane_limits,
                        },
                    ) {
                        overlay_ok = false;
                        break;
                    }
                }
                if !overlay_ok {
                    break;
                }
            }
        }
        if !overlay_ok {
            frame.images.clear();
            frame.placements.clear();
            next_pane_graphics.clear();
        } else if used_edge || used_native {
            graphics.retain_pane_materials(frame, pane_limits.images, used_edge);
        }
    }

    fn pane_chrome_limits(
        &self,
        rects: &[(String, Rect)],
        viewport: Size,
    ) -> crate::chrome_graphics::PaneLimits {
        let mut pane_images = 0_usize;
        let mut pane_placements = 0_usize;
        for (id, rect) in rects {
            if let Some(frame) = self.views.get(id).and_then(|view| view.frame.as_ref()) {
                pane_images = pane_images.saturating_add(frame.images.len());
                pane_placements =
                    pane_placements.saturating_add(bkpr_tui_framework::placement_budget(
                        frame,
                        self.pane_content(*rect).size(viewport),
                    ));
            }
            if let Some(view) = self.graphical_scene(id) {
                let (images, placements) = view.retained_budget();
                pane_images = pane_images.saturating_add(images);
                pane_placements = pane_placements.saturating_add(placements);
            }
        }
        crate::chrome_graphics::PaneLimits {
            images: bkpr_tui_framework::MAX_SCENE_IMAGES
                .saturating_sub(pane_images.saturating_add(NON_PANE_SCENE_IMAGE_RESERVE)),
            placements: bkpr_tui_framework::MAX_SCENE_PLACEMENTS
                .saturating_sub(pane_placements.saturating_add(NON_PANE_SCENE_PLACEMENT_RESERVE)),
        }
    }
    fn layout_rects(&self, size: Size) -> Vec<(String, Rect)> {
        let (_, content) = self.screen_geometry(size);
        let mut rects = Vec::new();
        if let Some(window) = self.state.current_window(&self.registry) {
            layout_rects(window.layout.as_ref(), content, &mut rects);
        }
        rects
    }
    fn zoom_presentation(&self, size: Size) -> Option<(String, Rect)> {
        let pane = self.state.zoom_pane()?;
        Some((pane.to_owned(), self.screen_geometry(size).1))
    }
    fn rects(&self, size: Size) -> Vec<(String, Rect)> {
        if let Some(pane) = self.zoom_presentation(size) {
            return vec![pane];
        }
        self.layout_rects(size)
    }
    fn pane_retiring(&self, pane: &str) -> bool {
        self.retiring
            .iter()
            .any(|retired| retired.attached.metadata.pane_id == pane)
            || self
                .retiring_candidates
                .iter()
                .any(|candidate| candidate.pane == pane)
    }
    fn placeholder(&self, pane: &str) -> String {
        let Some(notice) = self.pane_notice(pane, false) else {
            return "Opening pane".into();
        };
        let title = notice
            .title
            .split_once(' ')
            .map_or(notice.title, |(_, text)| text);
        if notice.detail.is_empty() {
            format!("{title} {}", notice.hint)
        } else if notice.hint.is_empty() {
            format!("{title} {}", notice.detail)
        } else {
            format!("{title} {}\n{}", notice.detail, notice.hint)
        }
    }

    fn pane_notice(&self, pane: &str, has_frame: bool) -> Option<pane_feedback::NoticeText<'_>> {
        use pane_feedback::NoticeText;
        if let Some(error) = self.view_failures.get(pane) {
            return Some(NoticeText::pane(
                "\u{f0026} Could not open pane",
                &error.summary,
                "Ctrl-b !  Details",
                Role::Error,
            ));
        }
        if let Some(failure) = self
            .input_failures
            .get(pane)
            .and_then(|failures| failures.iter().flatten().find(|failure| failure.stopped))
        {
            let title = if failure.lane == updates::InputLane::Clipboard {
                "\u{f0026} Clipboard access stopped"
            } else {
                "\u{f0026} Pane input stopped"
            };
            return Some(NoticeText::pane(
                title,
                "",
                "Ctrl-b !  Details",
                Role::Error,
            ));
        }
        if has_frame || self.is_chat_pane(pane) {
            return None;
        }
        if self
            .registry
            .graphical_panes
            .iter()
            .any(|info| info.id == pane)
        {
            let (title, detail) = if self.colors.graphics.supported() {
                if self
                    .graphical_views
                    .get(pane)
                    .and_then(|graphical| graphical.view.as_ref())
                    .is_some_and(graphical_view::View::too_large)
                {
                    (
                        "Graphical view is too large",
                        "Shrink this pane to display it.",
                    )
                } else {
                    ("Loading graphical display…", "")
                }
            } else if self.colors.graphics.resolved() {
                (
                    "Graphical pane not displayed",
                    "Kitty graphics support is required.",
                )
            } else {
                ("Checking graphics support…", "")
            };
            return Some(NoticeText::pane(title, detail, "", Role::Muted));
        }
        match self
            .registry
            .panes
            .iter()
            .find(|info| info.id == pane)
            .map(|info| &info.status)
        {
            status @ (None | Some(PaneStatus::Stopped | PaneStatus::Exited)) => {
                let title = if status == Some(&PaneStatus::Exited) {
                    "\u{f0159} Process exited"
                } else {
                    "\u{f0159} No process running"
                };
                let body = if self.options.read_only {
                    "This client is read-only."
                } else {
                    "Ctrl-b R  Open a new shell here"
                };
                return Some(NoticeText::pane(title, body, "", Role::Muted));
            }
            Some(PaneStatus::Running) => {}
        }
        if self
            .views
            .get(pane)
            .is_some_and(|view| view.retirement_requested)
            || self.pane_retiring(pane)
        {
            return Some(NoticeText::pane(
                "\u{f0150} Waiting for previous view",
                "Finishing operations already accepted.",
                "",
                Role::Warning,
            ));
        }
        None
    }
    fn badge(&self, pane: &str) -> Option<&'static str> {
        if self.view_failures.contains_key(pane) {
            return Some("VIEW ERROR");
        }
        if let Some(failures) = self.input_failures.get(pane) {
            if [0, 2].into_iter().any(|index| {
                failures[index]
                    .as_ref()
                    .is_some_and(|failure| failure.stopped)
            }) {
                return Some("INPUT ERROR");
            }
            if failures[1].as_ref().is_some_and(|failure| failure.stopped) {
                return Some("CLIPBOARD ERROR");
            }
        }
        if let Some(info) = self.registry.panes.iter().find(|info| info.id == pane) {
            match info.status {
                PaneStatus::Stopped => return Some("STOPPED"),
                PaneStatus::Exited => {
                    return Some(
                        if self
                            .views
                            .get(pane)
                            .is_some_and(|view| view.frame.is_some())
                        {
                            "EXITED SCENE"
                        } else {
                            "EXITED"
                        },
                    );
                }
                PaneStatus::Running => {}
            }
        }
        match self.views.get(pane) {
            Some(view) if view.retirement_requested => Some("RETIRING"),
            Some(view) if view.frame.is_some() => None,
            _ => Some("UNPROJECTED"),
        }
    }
    fn device_busy(&self, pane: &str, view: &str) -> bool {
        self.responses
            .iter()
            .any(|response| response.pane == pane && response.view == view)
            || self.consent.as_ref().is_some_and(|consent| {
                consent.pane == pane
                    && consent.view == view
                    && (consent.reply.is_some() || consent.state.sent)
            })
            || self
                .paste_target
                .as_ref()
                .is_some_and(|(origin, target)| origin == pane && target == view)
    }
    fn reap_responses(&mut self) {
        let mut index = 0;
        while index < self.responses.len() {
            match self.responses[index].receipt.try_recv() {
                Ok(result) => {
                    let response = self.responses.swap_remove(index);
                    if let Err(error) = result
                        && let Err(error) = self.scope_input_result(Err(error))
                    {
                        let error = error.context(format!(
                            "pane {} view {} clipboard response",
                            response.pane, response.view,
                        ));
                        self.report_failure("Couldn't complete the clipboard transfer.", &error);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => index += 1,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let response = self.responses.swap_remove(index);
                    let error = transport::mark_outcome_unknown(anyhow::anyhow!(
                        "pane {} view {} clipboard completion disconnected",
                        response.pane,
                        response.view
                    ));
                    self.report_failure("The clipboard transfer couldn't be confirmed.", &error);
                }
            }
        }
    }
    fn retire_view(&mut self, pane: &str, wait_policy: bool) -> Result<()> {
        self.retire_pane_feedback(pane);
        let Some(attached) = self.views.get(pane) else {
            return Ok(());
        };
        let target = (pane.to_owned(), attached.view.clone());
        let had_retirement_error = attached.retirement_error.is_some();
        self.cancel_pointer(pane, &target.1);
        let cancellation = self.flush_pointer_releases();
        let completed = self.execution_completed(pane);
        if completed {
            // No execution remains to receive a previously deferred focus-out.
            self.views.get_mut(pane).unwrap().retirement_focus_out = false;
        }
        let focus_out = !completed
            && !self.options.read_only
            && (self.notified_focus.as_ref() == Some(&target)
                || self.focus_out_pending.contains(&target));
        if wait_policy && self.device_busy(pane, &target.1) && !self.backgrounded {
            let attached = self.views.get_mut(pane).unwrap();
            attached.retirement_requested = true;
            attached.retirement_focus_out |= focus_out;
            return cancellation;
        }
        let ready = !self
            .pressed_pointers
            .borrow()
            .iter()
            .any(|pressed| pressed.origin.pane == pane && pressed.origin.view == target.1)
            && (!wait_policy
                || (!self.device_busy(pane, &target.1)
                    && !self
                        .held
                        .values()
                        .any(|held| held.pane == pane && held.view == target.1)));
        let receipt = match self.views.get_mut(pane).unwrap().retire(
            &self.input,
            pane,
            focus_out,
            wait_policy,
            ready,
        ) {
            Ok(receipt) => receipt,
            Err(error) => {
                let mut result = cancellation;
                accumulate_cleanup(&mut result, Err(error));
                return result;
            }
        };
        if !had_retirement_error && let Some(error) = &self.views[pane].retirement_error {
            self.report_failure("Couldn't finish detaching this pane.", error);
        }
        let Some(receipt) = receipt else {
            return cancellation;
        };
        self.focus_out_pending.remove(&target);
        self.lease_pending.remove(pane);
        if self.notified_focus.as_ref() == Some(&target) {
            self.notified_focus = None;
        }
        let attached = self.views.remove(pane).unwrap();
        self.held.retain(|_, held| held.pane != pane);
        self.retiring.push(RetiringView { attached, receipt });
        cancellation
    }
    fn reap_retiring(&mut self) -> Result<()> {
        let mut index = 0;
        while index < self.retiring.len() {
            match self.retiring[index].receipt.try_recv() {
                Ok(result) => {
                    let retired = self.retiring.swap_remove(index);
                    if let Err(error) = result {
                        let pane = retired.attached.metadata.pane_id.clone();
                        let error = error.context(format!(
                            "pane {pane} view {} detach failed; retirement not confirmed",
                            retired.attached.view,
                        ));
                        self.fail_view(
                            pane,
                            "Couldn't confirm that the pane view detached.",
                            &error,
                        );
                    }
                    drop(retired);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    index += 1;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let retired = self.retiring.swap_remove(index);
                    let pane = retired.attached.metadata.pane_id.clone();
                    let error = transport::mark_outcome_unknown(anyhow::anyhow!(
                        "pane {pane} view {} retirement completion disconnected",
                        retired.attached.view,
                    ));
                    self.fail_view(
                        pane,
                        "Couldn't confirm that the pane view detached.",
                        &error,
                    );
                    drop(retired);
                }
            }
        }
        Ok(())
    }
    fn pane_content(&self, rect: Rect) -> Rect {
        crate::controller::padded_content(rect, self.pane_padding)
    }

    /// Content cells of the presented chat pane.
    fn chat_rect(&self, size: Size) -> Option<Rect> {
        let pane = &self.presented_chat()?.id;
        self.rects(size)
            .into_iter()
            .find(|(id, _)| id == pane)
            .map(|(_, rect)| self.chat_content(rect))
    }

    fn chat_content(&self, rect: Rect) -> Rect {
        let inset = crate::controller::padded_content(rect, crate::appearance::FANCY_PANE_PADDING);
        if inset.width == 0 {
            content(rect)
        } else {
            inset
        }
    }

    fn sync_graphical_views(
        &mut self,
        size: Size,
        presented: &[(String, Rect)],
        visible: &HashSet<String>,
        foreground: bool,
    ) {
        if self.graphical_views.is_empty() && self.registry.graphical_panes.is_empty() {
            return;
        }
        let runtime = self.display_runtime.as_deref().filter(|_| {
            self.colors.graphics.supported() && !self.backgrounded && !self.socket.is_revoked()
        });
        self.graphical_views.retain(|pane, graphical| {
            let keep = runtime.is_some()
                && visible.contains(pane)
                && self
                    .registry
                    .graphical_panes
                    .iter()
                    .any(|info| info.id == *pane && info.source == graphical.source);
            if !keep {
                self.view_failures.remove(pane);
            }
            keep
        });
        let Some(runtime) = runtime else { return };
        let mut failed = Vec::new();
        for (pane, outer) in presented {
            if !visible.contains(pane) {
                continue;
            }
            let viewport = self.pane_content(*outer).size(size);
            let activate = foreground && self.lease_pending.contains(pane);
            if let Some(graphical) = self.graphical_views.get_mut(pane) {
                if let Some(view) = graphical.view.as_mut() {
                    view.resize(viewport, foreground, activate);
                    if activate {
                        self.lease_pending.remove(pane);
                    }
                }
                continue;
            }
            let Some(info) = self
                .registry
                .graphical_panes
                .iter()
                .find(|info| &info.id == pane)
            else {
                continue;
            };
            let target = bkpr_protocol::display::DisplayTarget {
                session_instance_id: runtime.to_owned(),
                pane_id: pane.clone(),
                source_id: info.source.id.clone(),
                source_generation: info.source.generation,
            };
            let view = match graphical_view::View::open(
                &self.socket,
                target,
                viewport,
                info.managed,
                activate,
            ) {
                Ok(view) => Some(view),
                Err(error) => {
                    failed.push((pane.clone(), error));
                    None
                }
            };
            if activate {
                self.lease_pending.remove(pane);
            }
            self.graphical_views.insert(
                pane.clone(),
                GraphicalView {
                    source: info.source.clone(),
                    view,
                    submitted: std::cell::Cell::new(None),
                },
            );
        }
        for (pane, error) in failed {
            self.fail_view(pane, "Could not open the graphical display.", &error);
        }
    }

    fn sync_views(
        &mut self,
        size: Size,
        layout: &[(String, Rect)],
        presented: &[(String, Rect)],
        foreground: bool,
    ) -> Result<()> {
        let visible = presented
            .iter()
            .filter(|(_, outer)| {
                let body = self.pane_content(*outer);
                body.height != 0 && body.width != 0
            })
            .map(|(id, _)| id.clone())
            .collect::<HashSet<_>>();
        let layout_visible = (layout != presented).then(|| {
            layout
                .iter()
                .filter(|(_, outer)| {
                    let body = self.pane_content(*outer);
                    body.height != 0 && body.width != 0
                })
                .map(|(id, _)| id.clone())
                .collect::<HashSet<_>>()
        });
        let layout_visible = layout_visible.as_ref().unwrap_or(&visible);
        self.lease_pending.retain(|pane| visible.contains(pane));
        if self
            .focus_intent
            .as_ref()
            .is_some_and(|intent| !visible.contains(&intent.pane))
        {
            self.focus_intent = None;
        }
        if self.backgrounded || self.layout_activation_pending != Some(self.selection_epoch) {
            self.layout_activation_pending = None;
        }
        if foreground && !visible.is_empty() && self.layout_activation_pending.take().is_some() {
            self.lease_pending.extend(visible.iter().cloned());
            self.request_pane_focus();
        }
        let activate_display = self.state.focused.as_ref().is_some_and(|id| {
            self.lease_pending.contains(id)
                && self
                    .registry
                    .graphical_panes
                    .iter()
                    .any(|pane| pane.id == *id && pane.managed)
        });
        self.sync_graphical_views(size, presented, &visible, foreground);
        if activate_display
            && self.state.focused.as_ref().is_some_and(|id| {
                !self.lease_pending.contains(id)
                    && self
                        .graphical_views
                        .get(id)
                        .is_some_and(|view| view.view.is_some())
            })
        {
            self.claim_display_focus();
        }
        self.pane_feedback
            .retain(|pane, _| visible.contains(pane) || layout_visible.contains(pane));
        let hidden_views: Vec<(String, String)> = self
            .views
            .iter()
            .filter(|(pane, attached)| {
                !attached.retirement_requested
                    && attached.spec.visible
                    && layout_visible.contains(*pane)
                    && !visible.contains(*pane)
            })
            .map(|(pane, attached)| (pane.clone(), attached.view.clone()))
            .collect();
        if !hidden_views.is_empty() {
            let mut cleanup = Ok(());
            for (pane, view) in &hidden_views {
                self.cancel_pointer(pane, view);
            }
            accumulate_cleanup(&mut cleanup, self.flush_pointer_releases());
            self.scope_input_result(cleanup)?;
        }
        let removed = self
            .views
            .keys()
            .filter(|id| {
                !(visible.contains(*id) || layout_visible.contains(*id))
                    || self.views[*id].retirement_requested
                    || self.view_failures.contains_key(*id)
                    || self
                        .registry
                        .panes
                        .iter()
                        .find(|p| p.id == **id)
                        .is_none_or(|p| p.status == PaneStatus::Stopped)
            })
            .cloned()
            .collect::<Vec<_>>();
        let hidden_candidates: Vec<(String, String)> = self
            .views
            .iter()
            .filter(|(pane, attached)| {
                !attached.retirement_requested
                    && attached.restore != RestorePhase::Suspended
                    && layout_visible.contains(*pane)
                    && !visible.contains(*pane)
                    && !self.view_failures.contains_key(*pane)
                    && (attached.spec.visible
                        || attached.spec.interactive
                        || attached.spec.clipboard)
            })
            .map(|(pane, attached)| (pane.clone(), attached.view.clone()))
            .collect();
        if self.consent.as_ref().is_some_and(|c| {
            (removed.contains(&c.pane) || hidden_candidates.iter().any(|(pane, _)| pane == &c.pane))
                && (!self.backgrounded || !c.state.sent)
        }) {
            let result = self.finish_consent(ClipboardResponse::denied());
            self.scope_input_result(result)?;
        }
        if !self.backgrounded
            && self.paste_target.as_ref().is_some_and(|(pane, _)| {
                removed.contains(pane) || hidden_candidates.iter().any(|(hidden, _)| hidden == pane)
            })
        {
            let result = self.abort_listing("paste origin left the visible layout");
            self.scope_input_result(result)?;
        }
        for id in removed {
            let result = self.retire_view(&id, true);
            self.scope_input_result(result)?;
        }
        let mut index = 0;
        while index < self.retiring_candidates.len() {
            let candidate = &mut self.retiring_candidates[index];
            let result = candidate
                .attached
                .retire(&self.input, &candidate.pane, false, true, true);
            match result {
                Ok(Some(receipt)) => {
                    let candidate = self.retiring_candidates.swap_remove(index);
                    self.retiring.push(RetiringView {
                        attached: candidate.attached,
                        receipt,
                    });
                }
                Ok(None) => index += 1,
                Err(error) => {
                    self.scope_input_result(Err(error))?;
                    index += 1;
                }
            }
        }
        let focused = presented
            .iter()
            .position(|(id, _)| Some(id) == self.state.focused.as_ref());
        for index in focused
            .into_iter()
            .chain((0..presented.len()).filter(|index| Some(*index) != focused))
        {
            let (id, rect) = &presented[index];
            let rect = self.pane_content(*rect);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let local = rect.size(size);
            let mut spec = self.spec(local);
            if self
                .input_failures
                .get(id)
                .and_then(|failures| failures[1].as_ref())
                .is_some_and(|failure| failure.stopped)
            {
                spec.clipboard = false;
            }
            if !self
                .registry
                .panes
                .iter()
                .any(|p| p.id == *id && p.status == PaneStatus::Running)
            {
                spec.input = false;
                spec.interactive = false;
                spec.clipboard = false;
            }
            if let Some(attached) = self.views.get(id) {
                if attached.retirement_requested {
                    continue;
                }
                match attached.restore {
                    RestorePhase::CheckpointPending | RestorePhase::FinalPending => continue,
                    RestorePhase::Suspended => {
                        let view = attached.view.clone();
                        let mut step = spec.clone();
                        step.visible = true;
                        step.interactive = false;
                        step.clipboard = false;
                        if self.queue_control(
                            id,
                            PaneRequest::Update {
                                view_id: view,
                                spec: step.clone(),
                            },
                        )? {
                            let attached = self.views.get_mut(id).unwrap();
                            attached.spec = step;
                            attached.restore = RestorePhase::CheckpointPending;
                            attached.metadata.clipboard = None;
                            attached.clipboard_id = None;
                        }
                    }
                    RestorePhase::CheckpointObserved => {
                        if same_view_spec(&spec, &attached.spec) {
                            let attached = self.views.get_mut(id).unwrap();
                            attached.spec = spec;
                            attached.restore = RestorePhase::Active;
                            self.lease_pending.remove(id);
                            continue;
                        }
                        let view = attached.view.clone();
                        let activate =
                            self.lease_pending.contains(id) && spec.interactive && foreground;
                        let request = if activate {
                            PaneRequest::Activate {
                                view_id: view,
                                spec: spec.clone(),
                            }
                        } else {
                            PaneRequest::Update {
                                view_id: view,
                                spec: spec.clone(),
                            }
                        };
                        let reassert_focus =
                            activate && spec.input && self.state.focused.as_ref() == Some(id);
                        if self.queue_control(id, request)? {
                            let attached = self.views.get_mut(id).unwrap();
                            attached.spec = spec;
                            attached.restore = RestorePhase::FinalPending;
                            self.lease_pending.remove(id);
                            if reassert_focus
                                && let Some(intent) = &mut self.focus_intent
                                && intent.pane == *id
                            {
                                intent.pending = true;
                            }
                        }
                    }
                    RestorePhase::Active => {
                        if attached.spec.clipboard
                            && !spec.clipboard
                            && self.device_busy(id, &attached.view)
                        {
                            continue;
                        }
                        if attached.spec.size != local
                            || !attached.spec.visible
                            || attached.spec.interactive != spec.interactive
                            || attached.spec.input != spec.input
                            || attached.spec.clipboard != spec.clipboard
                            || attached.spec.kitty_graphics != spec.kitty_graphics
                            || self.lease_pending.contains(id)
                        {
                            let view = attached.view.clone();
                            let activate =
                                self.lease_pending.contains(id) && spec.interactive && foreground;
                            let request = if activate {
                                PaneRequest::Activate {
                                    view_id: view,
                                    spec: spec.clone(),
                                }
                            } else {
                                PaneRequest::Update {
                                    view_id: view,
                                    spec: spec.clone(),
                                }
                            };
                            let reassert_focus =
                                activate && spec.input && self.state.focused.as_ref() == Some(id);
                            if self.queue_control(id, request)? {
                                let attached = self.views.get_mut(id).unwrap();
                                attached.spec = spec;
                                self.lease_pending.remove(id);
                                if reassert_focus
                                    && let Some(intent) = &mut self.focus_intent
                                    && intent.pane == *id
                                {
                                    intent.pending = true;
                                }
                            }
                        }
                    }
                }
            } else if !self.view_failures.contains_key(id)
                && self
                    .registry
                    .panes
                    .iter()
                    .any(|p| p.id == *id && p.status != PaneStatus::Stopped)
            {
                let key = format!("attach:{id}");
                if !self.jobs.contains(&key) && !self.jobs.is_full() && !self.pane_retiring(id) {
                    let socket = self.socket.to_owned();
                    let pane = id.clone();
                    let defer_activation =
                        foreground && spec.interactive && self.lease_pending.contains(id);
                    if let Err(error) = self.jobs.submit(key, move || {
                        attach(&socket, &pane, spec, defer_activation).map(|attached| {
                            Background::Attached {
                                pane,
                                attached: Box::new(attached),
                            }
                        })
                    }) {
                        self.fail_view(id.clone(), "Couldn't start loading this pane.", &error);
                    } else {
                        if defer_activation {
                            self.lease_pending.remove(id);
                        }
                        self.begin_pane_attach(id, local);
                    }
                }
            }
        }
        for (pane, view) in hidden_candidates {
            let Some(attached) = self.views.get(&pane) else {
                continue;
            };
            if attached.retirement_requested
                || self.view_failures.contains_key(&pane)
                || attached.restore == RestorePhase::Suspended
                || !(attached.spec.visible || attached.spec.interactive || attached.spec.clipboard)
            {
                continue;
            }
            if self.device_busy(&pane, &view) {
                continue;
            }
            let mut spec = attached.spec.clone();
            spec.visible = false;
            spec.interactive = false;
            spec.clipboard = false;
            if self.queue_control(
                &pane,
                PaneRequest::Update {
                    view_id: view,
                    spec: spec.clone(),
                },
            )? {
                let attached = self.views.get_mut(&pane).unwrap();
                attached.spec = spec;
                attached.restore = RestorePhase::Suspended;
                attached.metadata.clipboard = None;
                attached.clipboard_id = None;
            }
        }
        self.notify_focus()
    }
    fn application_has_focus(&self) -> bool {
        self.host_focused
            && self.state.form.is_none()
            && !self.picker_open()
            && self.image_viewer.is_none()
            && self.diagnostic_view.is_none()
            && !self.state.sidebar.active
            && self.sidebar_menu.is_none()
            && !self.search_open()
            && !self.consent_prompt_open()
    }

    fn focused_application(&self) -> Option<(String, String)> {
        let selected = self.state.focused.as_ref()?;
        let intended = self
            .focus_intent
            .as_ref()
            .is_some_and(|intent| &intent.pane == selected);
        let incumbent = self.notified_focus.as_ref().is_some_and(|(pane, view)| {
            pane == selected
                && self
                    .views
                    .get(pane)
                    .is_some_and(|attached| attached.view == *view)
        });
        if !intended && !incumbent {
            return None;
        }
        self.application_has_focus()
            .then(|| self.active())
            .flatten()
            .filter(|(pane, _)| {
                self.views
                    .get(pane)
                    .is_some_and(|view| view.restore == RestorePhase::Active)
            })
    }

    fn notify_focus(&mut self) -> Result<()> {
        self.settle_display_focus();
        let focused = self.focused_application();
        if focused != self.notified_focus
            && let Some(previous) = self.notified_focus.take()
        {
            self.focus_out_pending.insert(previous);
        }
        let pending = self.focus_out_pending.iter().cloned().collect::<Vec<_>>();
        for (pane, view) in pending {
            if !self.views.contains_key(&pane)
                || self.options.read_only
                || self.execution_completed(&pane)
                || self
                    .views
                    .get(&pane)
                    .is_some_and(|attached| attached.retirement_requested)
                || self.queue_control(
                    &pane,
                    PaneRequest::Focus {
                        view_id: view.clone(),
                        focused: false,
                    },
                )?
            {
                self.focus_out_pending.remove(&(pane, view));
            }
        }
        if (focused != self.notified_focus
            || self
                .focus_intent
                .as_ref()
                .is_some_and(|intent| intent.pending))
            && let Some((pane, view)) = &focused
            && (self.options.read_only
                || self.queue_control(
                    pane,
                    PaneRequest::Focus {
                        view_id: view.clone(),
                        focused: true,
                    },
                )?)
        {
            self.notified_focus = focused;
            if let Some(intent) = &mut self.focus_intent {
                intent.pending = false;
            }
        }
        Ok(())
    }
    fn confirm_reopen(&mut self) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot open a new shell");
        }
        let workspace = self.state.current(&self.registry).context("no workspace")?;
        let window = self
            .state
            .current_window(&self.registry)
            .context("no window")?;
        let pane_id = self.state.focused.as_ref().context("no focused pane")?;
        let pane = self
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == *pane_id)
            .context("focused pane record is unavailable")?;
        if pane.status == PaneStatus::Running {
            bail!("focused execution is still live; opening a new shell cannot replace it");
        }
        let mut projected = Vec::new();
        leaves(window.layout.as_ref(), &mut projected);
        if !projected.contains(pane_id)
            || pane.workspace_id.as_ref() != Some(&workspace.id)
            || pane.window_id.as_ref() != Some(&window.id)
        {
            bail!("focused pane is no longer owned and projected in this window");
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.open_form(
            FormKind::ReopenPane {
                workspace_id: workspace.id.clone(),
                window_id: window.id.clone(),
                expected_revision: window.revision,
                pane_id: pane_id.clone(),
                selection_epoch: self.selection_epoch,
                cwd: pane.foreground_cwd.as_ref().unwrap_or(&pane.cwd).clone(),
            },
            self.defaults()?.cwd.display().to_string(),
        )?;
        Ok(())
    }
    fn contextual_environment(&self) -> Result<(PathBuf, bool)> {
        if self.socket.is_remote()
            && let Some(pane) = self
                .state
                .focused
                .as_ref()
                .and_then(|id| self.registry.panes.iter().find(|pane| pane.id == *id))
        {
            Ok((pane.home.clone(), pane.isolated_environment))
        } else {
            let defaults = self.defaults()?;
            Ok((defaults.home.clone(), defaults.isolated_environment))
        }
    }
    /// The terminal whose directory a new one starts in. The chat has none, so
    /// it borrows one from its workspace.
    fn launch_origin(&self) -> Option<&PaneInfo> {
        let focused = self.state.focused.as_ref()?;
        let mut panes = self.registry.panes.iter();
        if self.is_chat_pane(focused) {
            panes.find(|pane| pane.workspace_id == self.state.workspace)
        } else {
            panes.find(|pane| pane.id == *focused)
        }
    }
    fn spawn(&mut self, size: Size, axis: Axis) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot create panes");
        }
        let workspace = self
            .state
            .current(&self.registry)
            .cloned()
            .context("create a workspace first")?;
        let window = self
            .state
            .current_window(&self.registry)
            .cloned()
            .context("no selected window")?;
        let parent = self.launch_origin();
        let defaults = self.defaults()?;
        let spec = PaneSpawnSpec {
            argv: defaults.argv.clone(),
            cwd: parent
                .map(|p| p.foreground_cwd.as_ref().unwrap_or(&p.cwd).clone())
                .unwrap_or_else(|| defaults.cwd.clone()),
            home: parent
                .map(|p| p.home.clone())
                .unwrap_or_else(|| defaults.home.clone()),
            size,
            title: None,
            isolated_environment: parent
                .map(|p| p.isolated_environment)
                .unwrap_or(defaults.isolated_environment),
        };
        let target = self.state.focused.clone().unwrap_or_default();
        self.manage(
            management::Command::Spawn {
                workspace,
                window,
                target,
                axis,
                spec,
            },
            None,
        )
    }
    fn show_existing(&mut self, pane: String) -> Result<()> {
        let owned = crate::controller::owned_pane(&self.registry, &pane)
            .context("pane no longer exists")?;
        let (workspace_id, window_id, leaf) = (
            owned.workspace.to_owned(),
            owned.window.to_owned(),
            owned.leaf,
        );
        let window = self
            .registry
            .workspaces
            .iter()
            .find(|entry| entry.id == workspace_id)
            .and_then(|entry| entry.windows.iter().find(|window| window.id == window_id))
            .cloned()
            .context("pane's owning window no longer exists")?;
        if self.state.workspace.as_ref() != Some(&workspace_id) {
            self.switch(workspace_id.clone());
        }
        if self.state.window.as_ref() != Some(&window_id) {
            self.switch_window(window_id.clone());
        }
        if !crate::controller::contains_leaf(window.layout.as_ref(), &pane) {
            if self.options.read_only {
                bail!("read-only client cannot restore a removed pane projection");
            }
            let target = self.state.focused.as_deref().unwrap_or("");
            let layout = Some(split_leaf(window.layout, target, leaf, Axis::Horizontal));
            return self.manage(
                management::Command::Single(Operation::LayoutUpdate {
                    workspace_id: workspace_id.clone(),
                    window_id: window_id.clone(),
                    expected_revision: window.revision,
                    layout,
                }),
                Some(management::Selection {
                    workspace: workspace_id,
                    window: window_id,
                    pane,
                }),
            );
        }
        self.focus(pane);
        Ok(())
    }
    fn fail_paste(
        &mut self,
        pane: &str,
        view: &str,
        error: anyhow::Error,
        extra: usize,
    ) -> anyhow::Error {
        self.cancel_pointer(pane, view);
        let mut deferred = self.deferred.borrow_mut();
        let not_dispatched = deferred.len() + extra;
        deferred.clear();
        self.pressed_pointers.borrow_mut().retain(|pressed| {
            pressed.admitted || pressed.origin.pane != pane || pressed.origin.view != view
        });
        let prior = error.downcast_ref::<updates::InputRejected>();
        let unknown_outcome = prior.is_some_and(|rejected| rejected.0.unknown_outcome);
        let stopped = not_dispatched > 0 || prior.is_some_and(|rejected| rejected.0.stopped);
        updates::InputRejected(updates::InputFailure {
            id: prior.map_or_else(updates::InputFailure::new_id, |rejected| rejected.0.id),
            pane_id: pane.into(),
            view_id: Some(view.into()),
            operation: "paste_contents",
            lane: updates::InputLane::Commands,
            stopped,
            unknown_outcome,
            capacity: false,
            not_dispatched,
            error: format!("{error:#}; following pane input was not dispatched"),
        })
        .into()
    }
    fn abort_listing(&mut self, reason: &str) -> Result<()> {
        let listing = self.paste_offer.take().is_some();
        let target = self.paste_target.take();
        if listing || !self.deferred.borrow().is_empty() {
            let (pane, view) = target.context("enhanced paste barrier lost its origin")?;
            return Err(self.fail_paste(&pane, &view, anyhow::anyhow!("{reason}"), 0));
        }
        Ok(())
    }
    fn finish_consent(&mut self, response: ClipboardResponse) -> Result<()> {
        let Some(mut consent) = self.consent.take() else {
            return Ok(());
        };
        if consent.state.paste {
            if response.result != ClipboardResult::Success && !self.deferred.borrow().is_empty() {
                return Err(self.fail_paste(
                    &consent.pane,
                    &consent.view,
                    anyhow::anyhow!("enhanced paste failed: {:?}", response.result),
                    0,
                ));
            }
            if response.result == ClipboardResult::Success {
                let result = self.enqueue(
                    &consent.pane,
                    PaneRequest::PasteContents {
                        view_id: consent.view.clone(),
                        contents: response.contents,
                        location: consent.state.request.location,
                        allow_unsafe: false,
                    },
                );
                if let Err(error) = result {
                    return Err(self.fail_paste(&consent.pane, &consent.view, error, 0));
                }
            }
            loop {
                let operation = self.deferred.borrow_mut().pop_front();
                let Some(operation) = operation else {
                    break;
                };
                if let Err(error) = self.dispatch_reserved(operation) {
                    return Err(self.fail_paste(&consent.pane, &consent.view, error, 1));
                }
            }
        } else {
            let result = if let Some(reservation) = consent.reservation.take() {
                self.input.send_response(reservation, response)
            } else {
                if consent.reply.is_none() {
                    consent.reply = Some(Operation::Pane {
                        pane_id: consent.pane.clone(),
                        request: PaneRequest::Clipboard {
                            view_id: consent.view.clone(),
                            request_id: consent.state.id.clone(),
                            response,
                        },
                    });
                }
                self.input.send_owned(&mut consent.reply)
            };
            match result {
                Ok(receipt) => {
                    self.responses.push(DeviceResponse {
                        pane: consent.pane.clone(),
                        view: consent.view.clone(),
                        receipt,
                    });
                    self.answered.insert(consent.pane, consent.state.id);
                }
                Err(error) => {
                    let retained =
                        consent.reply.is_some()
                            && error.downcast_ref::<updates::InputRejected>().is_some_and(
                                |rejected| !rejected.0.stopped && !rejected.0.unknown_outcome,
                            );
                    if retained {
                        self.consent = Some(consent);
                    } else {
                        self.answered.insert(consent.pane, consent.state.id);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    fn begin_consent(&mut self, out: &mut impl Write) -> Result<()> {
        let Some(consent) = self.consent.as_mut() else {
            return Ok(());
        };
        if !consent.state.paste && consent.reservation.is_none() {
            match self
                .input
                .reserve_response(&consent.pane, &consent.view, &consent.state.id)
            {
                Ok(reservation) => consent.reservation = Some(reservation),
                Err(error) => {
                    if error
                        .downcast_ref::<updates::InputRejected>()
                        .is_some_and(|rejected| rejected.0.stopped || rejected.0.unknown_outcome)
                    {
                        let consent = self.consent.take().unwrap();
                        self.answered.insert(consent.pane, consent.state.id);
                    }
                    return Err(error);
                }
            }
        }
        let native_id = std::mem::take(&mut consent.state.id);
        consent.state.id = format!("a{}g{}_{}", self.namespace.0, self.namespace.1, native_id);
        let answer = begin_clipboard(out, &mut consent.state);
        consent.state.id = native_id;
        let answer = answer?;
        if let Some(answer) = answer {
            self.finish_consent(answer)?;
        }
        Ok(())
    }
    fn drain_responses(&mut self) -> Result<()> {
        let mut result = Ok(());
        for response in self.responses.drain(..) {
            accumulate_cleanup(
                &mut result,
                response
                    .receipt
                    .recv()
                    .context("device reply worker stopped before completion")
                    .and_then(|result| result),
            );
        }
        result
    }
    fn clipboard(&mut self, out: &mut impl Write, composer_wire_active: bool) -> Result<()> {
        if !composer_wire_active {
            self.identity_clipboard(out)?;
        }
        self.answered.retain(|pane, id| {
            self.views
                .get(pane)
                .is_some_and(|view| view.clipboard_id.as_ref() == Some(&*id))
        });
        if self.consent.as_ref().is_some_and(|consent| {
            !consent.state.paste
                && self.views.get(&consent.pane).is_none_or(|view| {
                    self.view_failures.contains_key(&consent.pane)
                        || view.restore != RestorePhase::Active
                        || view.clipboard_id.as_ref() != Some(&consent.state.id)
                })
        }) {
            let consent = self.consent.take().unwrap();
            self.notify(format!(
                "pane {} view {} clipboard grant expired or was revoked",
                consent.pane, consent.view
            ));
            if let Some(reply) = consent.reply {
                return Err(updates::InputFailure::admission(
                    &reply,
                    "clipboard grant expired before reply admission; response was not replayed",
                )
                .into());
            }
        }
        if self
            .consent
            .as_ref()
            .is_some_and(|consent| consent.reply.is_some())
        {
            // Retry only local non-admission, preserving the original bytes.
            self.finish_consent(ClipboardResponse::denied())?;
        }
        let pending = self
            .views
            .iter()
            .filter(|(id, view)| {
                !view.retirement_requested
                    && view.restore == RestorePhase::Active
                    && view.spec.clipboard
                    && !self.view_failures.contains_key(*id)
                    && view.metadata.clipboard.is_some()
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for pane in pending {
            let attached = self.views.get_mut(&pane).unwrap();
            let view = attached.view.clone();
            let pending = attached.metadata.clipboard.take().unwrap();
            if pending.view_id != view {
                let error = anyhow::anyhow!(
                    "pane {pane} clipboard grant does not belong to attached view {view}",
                );
                self.fail_view(
                    pane,
                    "Clipboard access is no longer valid for this pane.",
                    &error,
                );
                continue;
            }
            let id = &pending.request_id;
            if self.answered.get(&pane) == Some(id) {
                continue;
            }
            if self
                .consent
                .as_ref()
                .is_some_and(|c| c.pane == pane && c.state.id == *id)
            {
                continue;
            }
            if composer_wire_active
                || self.consent.is_some()
                || self.paste_offer.is_some()
                || self.state.form.is_some()
                || self.chat.editor_open()
                || self.picker_open()
            {
                let mut response = Some(Operation::Pane {
                    pane_id: pane.clone(),
                    request: PaneRequest::Clipboard {
                        view_id: view.clone(),
                        request_id: id.clone(),
                        response: ClipboardResponse::denied(),
                    },
                });
                match self.input.send_owned(&mut response) {
                    Ok(receipt) => {
                        self.responses.push(DeviceResponse {
                            pane: pane.clone(),
                            view,
                            receipt,
                        });
                        self.answered.insert(pane, id.clone());
                    }
                    Err(error) => {
                        if response.is_some()
                            && error.downcast_ref::<updates::InputRejected>().is_some_and(
                                |rejected| !rejected.0.stopped && !rejected.0.unknown_outcome,
                            )
                        {
                            self.views.get_mut(&pane).unwrap().metadata.clipboard = Some(pending);
                        } else {
                            self.answered.insert(pane, id.clone());
                        }
                        return Err(error);
                    }
                }
                continue;
            }
            let allowed = self.options.clipboard_policy == "allow"
                || matches!(pending.request.operation, ClipboardOperation::Write { .. });
            if !allowed {
                self.retire_display_inspection();
            }
            self.consent = Some(DeviceConsent {
                choices: ChoiceRow::default(),
                pane,
                view,
                reply: None,
                reservation: None,
                state: Consent {
                    id: pending.request_id,
                    request: pending.request,
                    started: Instant::now(),
                    sent: false,
                    allowed,
                    contents: Vec::new(),
                    available: Vec::new(),
                    enhanced_supported: self.enhanced_supported,
                    paste: false,
                    password: None,
                },
            });
        }
        if let Some(consent) = self.consent.as_mut() {
            consent.state.enhanced_supported = self.enhanced_supported;
        }
        if !composer_wire_active
            && self
                .consent
                .as_ref()
                .is_some_and(|consent| consent.state.allowed && !consent.state.sent)
        {
            self.begin_consent(out)?;
        }
        Ok(())
    }
    fn paste_reply(&mut self, response: &[u8]) -> Result<()> {
        let listing = self.paste_offer.is_some();
        match paste_offer_packet(&mut self.paste_offer, response) {
            Ok(Some(mut consent)) => {
                let (pane, view) = self
                    .paste_target
                    .take()
                    .context("enhanced paste listing lost its origin")?;
                consent.allowed = true;
                self.consent = Some(DeviceConsent {
                    choices: ChoiceRow::default(),
                    pane,
                    view,
                    state: consent,
                    reply: None,
                    reservation: None,
                });
            }
            Ok(None) if !listing && self.paste_offer.is_some() => {
                if self.paste_target.is_some() {
                    return Ok(());
                }
                if self.options.read_only
                    || self.consent_prompt_open()
                    || self.state.sidebar.active
                    || self.picker_open()
                    || self.sidebar_menu.is_some()
                {
                    self.paste_offer = None;
                    return Ok(());
                }
                self.paste_target = self.active();
                if self.paste_target.is_none() {
                    self.paste_offer = None;
                    self.notify(
                        "Enhanced paste has no focused pane; no input was dispatched".into(),
                    );
                }
            }
            Ok(None) if listing && self.paste_offer.is_none() => {
                let (pane, view) = self
                    .paste_target
                    .take()
                    .context("completed enhanced paste listing lost its origin")?;
                // Empty clipboard is a successful no-op, not a broken input
                // stream. Release the already accepted suffix in original order.
                loop {
                    let operation = self.deferred.borrow_mut().pop_front();
                    let Some(operation) = operation else {
                        break;
                    };
                    if let Err(error) = self.dispatch_reserved(operation) {
                        return Err(self.fail_paste(&pane, &view, error, 1));
                    }
                }
                self.notify("Clipboard has no paste content; following input released".into());
            }
            Ok(None) => {}
            Err(error) => {
                self.paste_offer = None;
                if let Some((pane, view)) = self.paste_target.take().or_else(|| self.active()) {
                    return Err(self.fail_paste(&pane, &view, error, 0));
                }
                self.notify(format!("Enhanced paste offer rejected: {error:#}"));
            }
        }
        Ok(())
    }
    fn choose_clipboard(&mut self, choice: Choice) -> Result<()> {
        if self.clipboard_prompt_open() {
            match choice {
                Choice::Cancel => self.finish_consent(ClipboardResponse::denied())?,
                Choice::Affirm => {
                    let consent = self.consent.as_mut().unwrap();
                    consent.choices.cancel_press();
                    consent.state.allowed = true;
                }
            }
        }
        Ok(())
    }

    fn choose_form(&mut self, choice: Choice, size: Size) {
        match choice {
            Choice::Cancel => self.cancel_modal(),
            Choice::Affirm => {
                let local = self.modal_geometry(size).1.size(size);
                if let Some(form) = &mut self.state.form
                    && modal_form::choices_enabled(
                        form,
                        local,
                        self.options.read_only,
                        &self.registry,
                    )[1]
                {
                    form.choices.cancel_press();
                    form.confirmed = true;
                    self.submit_form(size);
                }
            }
        }
    }

    fn submit_form(&mut self, size: Size) {
        if let Err(error) = self.apply_form(size) {
            let ambiguous = transport::outcome_unknown(&error);
            self.report_failure("Couldn't complete this action.", &error);
            if let Some(form) = &mut self.state.form {
                form.ambiguous |= ambiguous;
                form.error = Some(if ambiguous {
                    "The result couldn't be confirmed. Don't repeat this action.".into()
                } else {
                    "Couldn't complete this action. Ctrl-b ! opens diagnostics.".into()
                });
            }
        }
    }

    fn apply_form(&mut self, size: Size) -> Result<()> {
        let Some(form) = self.state.form.as_ref().cloned() else {
            return Ok(());
        };
        if form.pending.is_some() || form.ambiguous {
            bail!(
                "submission already pending or unconfirmed; inspect the result before submitting again"
            );
        }
        match form.kind {
            FormKind::ConfirmClipboardPaths(paths) => {
                if form.confirmed
                    && modal_form::clipboard_paths_visible(
                        self.modal_geometry(size).1.size(size),
                        &paths,
                    )
                {
                    self.confirm_composer_paths(paths);
                }
            }
            FormKind::StopSession(target) => {
                anyhow::ensure!(
                    !self.options.read_only,
                    "read-only client cannot stop a session"
                );
                anyhow::ensure!(
                    form.confirmed && form.error.is_none(),
                    "session stop is not confirmed"
                );
                let key = target.key();
                self.session_action = Some(SessionAction::Stop(target));
                self.state.form.as_mut().unwrap().pending = Some(key);
            }
            FormKind::ProjectDetails => self.state.cancel(),
            FormKind::ReopenPane {
                workspace_id,
                window_id,
                expected_revision,
                pane_id,
                selection_epoch,
                cwd,
            } => {
                if self.options.read_only {
                    bail!("read-only client cannot open a new shell");
                }
                if selection_epoch != self.selection_epoch
                    || self.state.workspace.as_ref() != Some(&workspace_id)
                    || self.state.window.as_ref() != Some(&window_id)
                    || self.state.focused.as_ref() != Some(&pane_id)
                {
                    bail!("selection changed while confirming the new shell; reopen confirmation");
                }
                if self
                    .registry
                    .panes
                    .iter()
                    .any(|pane| pane.id == pane_id && pane.status == PaneStatus::Running)
                {
                    bail!("focused execution is still live; it was not replaced");
                }
                let (home, isolated_environment) = self.contextual_environment()?;
                self.manage(
                    management::Command::Reopen {
                        workspace_id,
                        window_id,
                        expected_revision,
                        pane_id,
                        spec: PaneSpawnSpec {
                            argv: self.defaults()?.argv.clone(),
                            cwd: if form.selection == 1 {
                                self.defaults()?.cwd.clone()
                            } else {
                                cwd
                            },
                            home,
                            size,
                            title: None,
                            isolated_environment,
                        },
                    },
                    None,
                )?;
            }
            FormKind::CreateWorkspace => {
                if self.options.read_only {
                    bail!("read-only client cannot create workspaces");
                }
                let cwd = form.fields.directory();
                self.manage(
                    management::Command::Create {
                        name: (!form.fields.primary.value.trim().is_empty())
                            .then_some(form.fields.primary.value),
                        spec: PaneSpawnSpec {
                            argv: self.defaults()?.argv.clone(),
                            cwd,
                            home: self.defaults()?.home.clone(),
                            size,
                            title: None,
                            isolated_environment: self.defaults()?.isolated_environment,
                        },
                    },
                    None,
                )?;
            }
            FormKind::CreateWindow => {
                if self.options.read_only {
                    bail!("read-only client cannot create windows");
                }
                let workspace = self.form_workspace(form.target.as_ref())?;
                let cwd = form.fields.directory();
                let (home, isolated_environment) = self.contextual_environment()?;
                self.manage(
                    management::Command::CreateWindow {
                        workspace_id: workspace.id,
                        expected_revision: workspace.revision,
                        name: (!form.fields.primary.value.trim().is_empty())
                            .then_some(form.fields.primary.value),
                        spec: PaneSpawnSpec {
                            argv: self.defaults()?.argv.clone(),
                            cwd,
                            home,
                            size,
                            title: None,
                            isolated_environment,
                        },
                    },
                    None,
                )?;
            }
            FormKind::RenameWindow => {
                if self.options.read_only {
                    bail!("read-only client cannot rename windows");
                }
                if form.fields.primary.value.trim().is_empty() {
                    bail!("window name cannot be empty");
                }
                let (workspace_id, window) = self.form_window(form.target.as_ref())?;
                self.operation(Operation::WindowRename {
                    workspace_id,
                    window_id: window.id,
                    expected_revision: window.revision,
                    name: form.fields.primary.value,
                })?;
            }
            FormKind::RenameWorkspace => {
                if self.options.read_only {
                    bail!("read-only client cannot rename workspaces");
                }
                if form.fields.primary.value.trim().is_empty() {
                    bail!("workspace name cannot be empty");
                }
                let workspace = self.form_workspace(form.target.as_ref())?;
                self.operation(Operation::WorkspaceRename {
                    workspace_id: workspace.id,
                    expected_revision: workspace.revision,
                    name: form.fields.primary.value,
                })?;
            }
            FormKind::RenamePane => {
                if self.options.read_only {
                    bail!("read-only client cannot rename panes");
                }
                if form.fields.primary.value.trim().is_empty() {
                    bail!("terminal name cannot be empty");
                }
                self.operation(Operation::PaneRename {
                    pane_id: self.form_pane(form.target.as_ref())?,
                    title: form.fields.primary.value,
                })?;
            }
            FormKind::CreateDisplay { placement, managed } => {
                anyhow::ensure!(
                    !self.options.read_only,
                    "read-only client cannot add displays"
                );
                let operation = if managed {
                    anyhow::ensure!(
                        !form.fields.primary.value.trim().is_empty(),
                        "enter a shell command"
                    );
                    let cwd = form.fields.directory();
                    Operation::GraphicalLaunch {
                        spec: GraphicalLaunchSpec {
                            placement,
                            title: "Graphical app".into(),
                            argv: Vec::new(),
                            shell_command: Some(form.fields.primary.value),
                            cwd,
                            width: 1280,
                            height: 720,
                        },
                    }
                } else {
                    anyhow::ensure!(
                        self.external_warning_presented,
                        "show the external display warning before attaching"
                    );
                    Operation::GraphicalAttach {
                        spec: GraphicalAttachSpec {
                            placement,
                            title: "External display".into(),
                            socket: std::path::PathBuf::from(&form.fields.primary.value),
                        },
                    }
                };
                self.operation(operation)?;
            }
            FormKind::CloseDisplay { pane } => {
                if form.confirmed && !self.options.read_only {
                    self.operation(Operation::PaneTerminate { pane_id: pane })?;
                }
            }
            FormKind::DisplayControl {
                target,
                control,
                agents,
            } => {
                let (_, agent) = agents
                    .get(form.selection)
                    .context("no selected agent binding")?;
                let action = bkpr_protocol::display::DisplayAction::Grant {
                    expected_revision: control.revision,
                    agent: agent.clone(),
                };
                self.queue_display_control(target, action, graphical_ui::Stage::Granted)?;
            }
            FormKind::TerminatePane => {
                if form.confirmed {
                    if self.options.read_only {
                        bail!("read-only client cannot terminate panes");
                    }
                    self.operation(Operation::PaneTerminate {
                        pane_id: self.form_pane(form.target.as_ref())?,
                    })?;
                }
            }
            FormKind::CloseWindow => {
                if form.confirmed {
                    if self.options.read_only {
                        bail!("read-only client cannot close windows");
                    }
                    let (workspace_id, window) = self.form_window(form.target.as_ref())?;
                    self.operation(Operation::WindowClose {
                        workspace_id,
                        window_id: window.id,
                        expected_revision: window.revision,
                    })?;
                }
            }
            FormKind::CloseWorkspace => {
                if form.confirmed {
                    if self.options.read_only {
                        bail!("read-only client cannot close workspaces");
                    }
                    let workspace = self.form_workspace(form.target.as_ref())?;
                    self.operation(Operation::WorkspaceClose {
                        workspace_id: workspace.id,
                        expected_revision: workspace.revision,
                    })?;
                }
            }
        }
        Ok(())
    }
    fn directional_target<'a>(&self, key: &str, rects: &'a [(String, Rect)]) -> Option<&'a str> {
        let (_, current) = rects
            .iter()
            .find(|(id, _)| Some(id) == self.state.focused.as_ref())?;
        let cx = i64::from(current.x) * 2 + i64::from(current.width);
        let cy = i64::from(current.y) * 2 + i64::from(current.height);
        rects
            .iter()
            .filter(|(id, _)| Some(id) != self.state.focused.as_ref())
            .filter_map(|(id, r)| {
                let dx = i64::from(r.x) * 2 + i64::from(r.width) - cx;
                let dy = i64::from(r.y) * 2 + i64::from(r.height) - cy;
                let valid = match key {
                    "ArrowLeft" => dx < 0,
                    "ArrowRight" => dx > 0,
                    "ArrowUp" => dy < 0,
                    "ArrowDown" => dy > 0,
                    _ => false,
                };
                valid.then_some((id, dx * dx + dy * dy))
            })
            .min_by_key(|(_, distance)| *distance)
            .map(|(id, _)| id.as_str())
    }
    fn directional(&mut self, key: &str, rects: &[(String, Rect)]) {
        if let Some(id) = self.directional_target(key, rects).map(str::to_owned) {
            self.focus(id);
        }
    }
    fn form_workspace(&self, target: Option<&(SidebarTarget, u64)>) -> Result<Workspace> {
        if let Some((SidebarTarget::Workspace(id), revision)) = target {
            let mut workspace = self
                .registry
                .workspaces
                .iter()
                .find(|workspace| workspace.id == *id)
                .context("selected workspace no longer exists")?
                .clone();
            workspace.revision = *revision;
            Ok(workspace)
        } else {
            bail!("workspace was unavailable when the form opened; reopen the form")
        }
    }
    fn form_window(&self, target: Option<&(SidebarTarget, u64)>) -> Result<(String, Window)> {
        let Some((SidebarTarget::Window { workspace, window }, revision)) = target else {
            bail!("window was unavailable when the form opened; reopen the form");
        };
        let mut document = self
            .registry
            .workspaces
            .iter()
            .find(|entry| entry.id == *workspace)
            .and_then(|entry| entry.windows.iter().find(|entry| entry.id == *window))
            .cloned()
            .context("selected window no longer exists")?;
        document.revision = *revision;
        Ok((workspace.clone(), document))
    }
    fn form_pane(&self, target: Option<&(SidebarTarget, u64)>) -> Result<String> {
        match target {
            Some((SidebarTarget::Pane { pane, .. }, _)) => Ok(pane.clone()),
            Some((SidebarTarget::Workspace(_) | SidebarTarget::Window { .. }, _)) => {
                bail!("selected item is not a terminal")
            }
            None => self
                .state
                .form
                .as_ref()
                .and_then(|form| form.restore.clone())
                .context("original terminal is unavailable"),
        }
    }
    fn edit_sidebar(&mut self, close: bool) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot rename or close items");
        }
        let target = self
            .state
            .sidebar
            .cursor
            .clone()
            .context("no selected sidebar item")?;
        let workspace = self
            .registry
            .workspaces
            .iter()
            .find(|workspace| workspace.id == target.workspace())
            .context("selected workspace no longer exists")?;
        let mut revision = workspace.revision;
        let (kind, value) = match &target {
            SidebarTarget::Workspace(_) if close => (FormKind::CloseWorkspace, String::new()),
            SidebarTarget::Workspace(_) => (FormKind::RenameWorkspace, workspace.name.clone()),
            SidebarTarget::Window { window, .. } => {
                let window = workspace
                    .windows
                    .iter()
                    .find(|entry| entry.id == *window)
                    .context("selected window no longer exists")?;
                revision = window.revision;
                if close {
                    (FormKind::CloseWindow, String::new())
                } else {
                    (FormKind::RenameWindow, window.name.clone())
                }
            }
            SidebarTarget::Pane { pane, .. } => {
                if let Some(display) = self
                    .registry
                    .graphical_panes
                    .iter()
                    .find(|entry| entry.id == *pane && entry.workspace_id == workspace.id)
                {
                    anyhow::ensure!(close, "graphical display renaming is not available");
                    return self.open_form(
                        FormKind::CloseDisplay {
                            pane: display.id.clone(),
                        },
                        String::new(),
                    );
                }
                if self.is_chat_pane(pane) {
                    anyhow::ensure!(close, "the workspace chat can't be renamed");
                    return self.operation(Operation::PaneTerminate {
                        pane_id: pane.clone(),
                    });
                }
                let pane = self
                    .registry
                    .panes
                    .iter()
                    .find(|entry| entry.id == *pane)
                    .context("selected terminal no longer exists")?;
                if pane.workspace_id.as_ref() != Some(&workspace.id) {
                    bail!("selected terminal no longer belongs to this workspace");
                }
                revision = workspace
                    .windows
                    .iter()
                    .find(|window| pane.window_id.as_ref() == Some(&window.id))
                    .context("selected terminal's owning window no longer exists")?
                    .revision;
                if close {
                    (FormKind::TerminatePane, String::new())
                } else {
                    (FormKind::RenamePane, pane.title.clone())
                }
            }
        };
        self.open_form(kind, value)?;
        self.state.form.as_mut().unwrap().target = Some((target, revision));
        Ok(())
    }
    fn activate_sidebar(&mut self, target: SidebarTarget, preserve_hover: bool) -> Result<()> {
        match target {
            SidebarTarget::Workspace(id) => {
                if !self.registry.workspaces.iter().any(|entry| entry.id == id) {
                    bail!("selected workspace no longer exists");
                }
                // A workspace isn't a view: reveal its last window, and leave
                // the current one alone.
                if self.state.workspace.as_ref() != Some(&id) {
                    self.switch(id);
                }
            }
            SidebarTarget::Window { workspace, window } => {
                if !self.registry.workspaces.iter().any(|entry| {
                    entry.id == workspace && entry.windows.iter().any(|entry| entry.id == window)
                }) {
                    bail!("selected window no longer exists");
                }
                if self.state.workspace.as_ref() != Some(&workspace) {
                    self.switch(workspace);
                }
                self.switch_window(window);
            }
            SidebarTarget::Pane { pane, .. } => self.show_existing(pane)?,
        }
        self.finish_sidebar(preserve_hover);
        Ok(())
    }
    fn tree_dispatch_action(action: crate::keyguide::Action) -> bool {
        use crate::keyguide::Action;
        matches!(
            action,
            Action::ActivateSelected
                | Action::CreateWorkspace
                | Action::CreateTerminal
                | Action::RenameSelected
                | Action::CloseSelected
                | Action::AttachDisplay
                | Action::LaunchDisplay
                | Action::TakeDisplayControl
                | Action::GrantDisplayControl
                | Action::StopSession
                | Action::ReopenPane
                | Action::SplitHorizontal
                | Action::SplitVertical
                | Action::RemovePaneFromLayout
                | Action::OpenChat
                | Action::MoveChat
                | Action::ToggleZoom
                | Action::MovePane(_)
                | Action::FocusPane(_)
                | Action::PreviousWorkspace
                | Action::NextWorkspace
                | Action::NextPane
                | Action::StartResize
                | Action::OpenFinder
                | Action::OpenRecovery
                | Action::ProjectDetails
                | Action::ReconnectSession
        )
    }
    /// Make the tree target current before an action that applies to it.
    fn sidebar_select(
        &mut self,
        target: &SidebarTarget,
        action: crate::keyguide::Action,
    ) -> Result<()> {
        // Activation makes its own selection and needs to know what was current.
        if action != crate::keyguide::Action::ActivateSelected {
            self.state.switch(target.workspace().into(), &self.registry);
            let window = match target {
                SidebarTarget::Workspace(_) => None,
                SidebarTarget::Window { window, .. } => Some(window.clone()),
                SidebarTarget::Pane { workspace, pane } => Some(
                    crate::controller::owned_pane(&self.registry, pane)
                        .filter(|owned| owned.workspace == workspace)
                        .context("selected pane no longer exists")?
                        .window
                        .to_owned(),
                ),
            };
            if let Some(window) = window {
                if !self.state.current(&self.registry).is_some_and(|workspace| {
                    workspace.windows.iter().any(|entry| entry.id == window)
                }) {
                    bail!("selected window no longer exists");
                }
                self.state.switch_window(window, &self.registry);
            }
            if let SidebarTarget::Pane { pane, .. } = target {
                self.state.focus(pane.clone());
            }
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            self.sync_chat();
        }
        self.state.sidebar.select(target.clone());
        Ok(())
    }
    pub(super) fn dispatch_tree_action(
        &mut self,
        target: Option<&SidebarTarget>,
        action: crate::keyguide::Action,
        size: Size,
        preserve_hover: bool,
    ) -> Result<()> {
        use crate::keyguide::Action;
        if let Some(target) = target {
            if !self
                .registry
                .workspaces
                .iter()
                .any(|workspace| workspace.id == target.workspace())
            {
                bail!("selected workspace no longer exists");
            }
            self.sidebar_select(target, action)?;
        }
        if action == Action::ToggleZoom
            && let Some(pane) = self.state.focused.clone()
        {
            self.focus(pane);
        }
        match action {
            Action::ActivateSelected => {
                let target = target.context("no selected native tree target")?;
                self.activate_sidebar(target.clone(), preserve_hover)?;
            }
            Action::RenameSelected => self.edit_sidebar(false)?,
            Action::CloseSelected => self.edit_sidebar(true)?,
            Action::AttachDisplay | Action::LaunchDisplay => {
                self.open_display_form(action == Action::LaunchDisplay)?
            }
            Action::TakeDisplayControl => {
                self.leave_sidebar();
                self.claim_display_focus();
            }
            Action::GrantDisplayControl => self.inspect_display_grant()?,
            Action::CreateWorkspace => self.open_form(FormKind::CreateWorkspace, String::new())?,
            Action::CreateTerminal => self.open_form(FormKind::CreateWindow, String::new())?,
            Action::ProjectDetails => self.open_form(FormKind::ProjectDetails, String::new())?,
            Action::OpenRecovery => self.begin_recovery(size),
            Action::ReopenPane => self.confirm_reopen()?,
            Action::SplitHorizontal => self.spawn(size, Axis::Horizontal)?,
            Action::SplitVertical => self.spawn(size, Axis::Vertical)?,
            Action::RemovePaneFromLayout => self.remove_focused()?,
            Action::OpenChat => {
                let workspace = self.state.workspace.clone().context("no workspace")?;
                self.open_chat(workspace, None)?;
                self.leave_sidebar();
            }
            Action::MoveChat => {
                self.move_chat()?;
                self.leave_sidebar();
            }
            Action::ToggleZoom => self.toggle_zoom()?,
            Action::MovePane(direction) => self.move_directional(direction.key(), size)?,
            Action::FocusPane(direction) => {
                let rects = self.layout_rects(size);
                self.directional(direction.key(), &rects);
            }
            Action::PreviousWorkspace | Action::NextWorkspace => {
                self.retire_resize();
                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                self.state.cycle_workspace(
                    &self.registry,
                    if action == Action::PreviousWorkspace {
                        -1
                    } else {
                        1
                    },
                );
                self.sync_chat();
                self.activate_layout();
            }
            Action::NextPane => {
                self.retire_resize();
                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                self.state.cycle_pane(&self.registry);
                self.select_current_lease();
            }
            Action::StartResize => self.begin_keyboard_resize(size)?,
            Action::OpenFinder => self.begin_finder(),
            _ => bail!("action is not available for a native tree target"),
        }
        Ok(())
    }
    fn sidebar_key(&mut self, event: &KeyEvent, size: Size) -> Result<bool> {
        use crate::keyguide::{Action, Context, Navigation};
        if self.state.prefix {
            return Ok(false);
        }
        if self.state.sidebar.active {
            self.refresh_guide(size);
            if !self.guide.usage_available
                && crate::keyguide::lookup_with(self.guide_context(), event, |_| true)
                    == Some(Action::FocusUsage)
            {
                self.state.suppressed.insert(event.key.clone());
                return Ok(true);
            }
        }
        let context = if self.state.sidebar.active {
            self.guide_context()
        } else {
            Context::Application
        };
        let action = self.binding_action(context, event)?;
        if action == Some(Action::ToggleSidebar) {
            if self.state.sidebar.active {
                self.leave_sidebar();
            } else {
                self.enter_sidebar();
            }
            self.state.suppressed.insert(event.key.clone());
            return Ok(true);
        }
        if !self.state.sidebar.active
            || matches!(action, Some(Action::CommandPrefix | Action::Detach))
        {
            return Ok(false);
        }
        self.state.suppressed.insert(event.key.clone());
        let page = (self.state.sidebar_rows(size, self.guide_rows(size)) / 2).max(1) as isize;
        if self.usage.focused {
            match action {
                Some(Action::LeaveSidebar) => self.usage.focused = false,
                Some(Action::ToggleUsageDetails) => self.usage.toggle_details(),
                Some(Action::Navigate(direction)) => {
                    if let Some(layout) = self.usage_layout(size) {
                        self.usage.scroll(
                            match direction {
                                Navigation::Previous => metric_card::Scroll::Rows(-1),
                                Navigation::Next => metric_card::Scroll::Rows(1),
                                Navigation::First => metric_card::Scroll::First,
                                Navigation::Last => metric_card::Scroll::Last,
                                Navigation::PagePrevious => metric_card::Scroll::Pages(-1),
                                Navigation::PageNext => metric_card::Scroll::Pages(1),
                            },
                            layout,
                        );
                    }
                }
                _ => {}
            }
            return Ok(true);
        }
        match action {
            Some(Action::FocusUsage) => {
                if self.usage_layout(size).is_some() {
                    self.usage.focused = true;
                    self.clear_tree_pointer();
                    self.popover.hide();
                }
            }
            Some(Action::LeaveSidebar) => self.leave_sidebar(),
            Some(Action::EnterSessions) => self.enter_sessions(),
            Some(Action::Navigate(direction)) => {
                self.tree.lock().unwrap().navigate(match direction {
                    Navigation::Previous => -1,
                    Navigation::Next => 1,
                    Navigation::First => isize::MIN,
                    Navigation::Last => isize::MAX,
                    Navigation::PagePrevious => -page,
                    Navigation::PageNext => page,
                });
            }
            Some(Action::FoldSidebar) => {
                self.clear_tree_pointer();
                self.tree.lock().unwrap().fold(Some(true));
            }
            Some(Action::UnfoldSidebar) => {
                self.clear_tree_pointer();
                self.tree.lock().unwrap().fold(Some(false));
            }
            Some(Action::ToggleFoldSidebar) => {
                self.clear_tree_pointer();
                self.tree.lock().unwrap().fold(None);
            }
            Some(Action::RefreshCi) => self.refresh_popup_ci(),
            Some(
                action @ (Action::ActivateSelected
                | Action::CreateWorkspace
                | Action::CreateTerminal
                | Action::RenameSelected
                | Action::CloseSelected
                | Action::StopSession
                | Action::OpenFinder
                | Action::ReconnectSession),
            ) => self.emit_tree_action(action, size),
            _ => {}
        }
        self.synchronize_tree_focus();
        Ok(true)
    }
    /// Take the focused pane out of its layout. A chat has no process to keep
    /// running unseen, so removing it closes the view.
    fn remove_focused(&mut self) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot change layouts");
        }
        let workspace = self.state.current(&self.registry).context("no workspace")?;
        let window = self
            .state
            .current_window(&self.registry)
            .context("no window")?;
        let pane = self.state.focused.clone().context("no focused pane")?;
        let operation = if self.is_chat_pane(&pane) {
            Operation::PaneTerminate { pane_id: pane }
        } else {
            Operation::LayoutUpdate {
                workspace_id: workspace.id.clone(),
                window_id: window.id.clone(),
                expected_revision: window.revision,
                layout: remove_leaf(window.layout.clone(), &pane),
            }
        };
        self.operation(operation)
    }
    fn move_directional(&mut self, key: &str, size: Size) -> Result<()> {
        if self.options.read_only {
            bail!("read-only client cannot rearrange panes");
        }
        let rects = self.layout_rects(size);
        let Some(target) = self.directional_target(key, &rects) else {
            self.notify("No pane in that direction; layout unchanged".into());
            return Ok(());
        };
        let workspace = self.state.current(&self.registry).context("no workspace")?;
        let window = self
            .state
            .current_window(&self.registry)
            .context("no window")?;
        if self.jobs.contains(&format!("manage:window:{}", window.id)) {
            bail!("Pane move waiting for pending window management; not queued");
        }
        let focused = self.state.focused.as_deref().context("no focused pane")?;
        let mut layout = window.layout.clone().context("window has no layout")?;
        exchange_leaves(&mut layout, focused, target);
        let operation = Operation::LayoutUpdate {
            workspace_id: workspace.id.clone(),
            window_id: window.id.clone(),
            expected_revision: window.revision,
            layout: Some(layout),
        };
        self.retire_resize();
        self.selection_focus_lost();
        self.operation(operation)
    }
    fn dispatch_key(
        &mut self,
        event: KeyEvent,
        out: &mut impl Write,
        size: Size,
        rects: &[(String, Rect)],
    ) -> Result<bool> {
        let local = self.state.prefix
            || self.state.form.is_some()
            || self.picker_open()
            || self.diagnostic_view.is_some()
            || self.state.sidebar.active
            || self.focused_history()
            || self.resize_capturing()
            || self.search_open();
        let local = local || self.chat_active();
        match self.key(event, out, size, rects) {
            Err(error) if error.downcast_ref::<updates::InputRejected>().is_some() => {
                self.scope_input_result(Err(error))?;
                Ok(false)
            }
            Err(error) if local => {
                self.report_failure("Couldn't complete this action.", &error);
                Ok(false)
            }
            result => result,
        }
    }
    fn key(
        &mut self,
        event: KeyEvent,
        out: &mut impl Write,
        size: Size,
        rects: &[(String, Rect)],
    ) -> Result<bool> {
        if event.action == KeyAction::Release && event.key == "Enter" {
            self.chat.question_enter_released();
        }
        match event.action {
            KeyAction::Repeat if self.role_keys.contains(&event.key) => return Ok(false),
            KeyAction::Release if self.role_keys.remove(&event.key) => return Ok(false),
            KeyAction::Press => {
                self.role_keys.remove(&event.key);
            }
            _ => {}
        }
        match event.action {
            KeyAction::Release if self.state.suppressed.remove(&event.key) => {
                self.search_release(&event.key);
                return Ok(false);
            }
            KeyAction::Repeat
                if self.state.suppressed.contains(&event.key)
                    && !self.local_repeat(&event)
                    && !self.search_repeat(&event.key) =>
            {
                return Ok(false);
            }
            KeyAction::Press => {
                self.cancel_held_key(&event.key)?;
                if self.held.get(&event.key).is_some_and(|held| held.pending) {
                    self.notify("Previous key release is awaiting input admission".into());
                    return Ok(false);
                }
                self.state.suppressed.remove(&event.key);
            }
            _ => {}
        }
        if event.action == KeyAction::Release {
            if !self.key_events_report_releases
                || graphical_input::modifier_index(&event.key).is_none()
            {
                self.display_key(&event);
            }
            self.search_release(&event.key);
            if let Some(held) = self.held.get_mut(&event.key) {
                held.release = event;
                held.pending = true;
            }
            self.flush_key_releases()?;
            return Ok(false);
        }
        if let Some(menu) = &mut self.sidebar_menu {
            if !self.held.contains_key(&event.key) {
                self.state.suppressed.insert(event.key.clone());
            }
            use crate::keyguide::{self, Action, Context, Navigation};
            match keyguide::lookup(Context::Menu, &event) {
                Some(Action::Cancel) => self.close_sidebar_menu(),
                Some(Action::Navigate(Navigation::Previous)) => menu.widget.navigate(false),
                Some(Action::Navigate(Navigation::Next)) => menu.widget.navigate(true),
                Some(Action::Submit) => {
                    if let Some(action) = menu.widget.selected().copied() {
                        self.choose_sidebar_menu(action, size);
                    }
                }
                _ => {}
            }
            return Ok(false);
        }
        if self.diagnostic_active() {
            use crate::keyguide::{self, Action, Context};
            self.state.suppressed.insert(event.key.clone());
            match keyguide::lookup(Context::Details, &event) {
                Some(Action::Cancel) => self.close_diagnostic()?,
                Some(Action::Navigate(navigation)) => {
                    let page = Self::diagnostic_geometry(size)
                        .content
                        .height
                        .saturating_sub(2)
                        .max(1);
                    self.diagnostic_view
                        .as_mut()
                        .unwrap()
                        .navigate(navigation, usize::from(page));
                }
                _ => {}
            }
            return Ok(false);
        }
        if self.image_viewer.is_some() {
            if crate::keyguide::lookup(self.guide_context(), &event)
                == Some(crate::keyguide::Action::Cancel)
            {
                self.close_image_viewer()?;
            }
            self.state.suppressed.insert(event.key);
            return Ok(false);
        }
        if event.action == KeyAction::Repeat
            && self.held.get(&event.key).is_some_and(|held| held.pending)
        {
            return Ok(false);
        }
        let was_resizing = self.resize_capturing();
        self.validate_resize(size);
        if was_resizing && !self.resize_capturing() {
            if !self.held.contains_key(&event.key) {
                self.state.suppressed.insert(event.key);
            }
            return Ok(false);
        }
        if self.guide_context() == crate::keyguide::Context::Resize
            && self.resize_key(&event, size)?
        {
            return Ok(false);
        }
        if self.state.prefix {
            // Kitty reports modifier key transitions separately from the key
            // carrying the command's text (e.g. ShiftLeft before '%').
            // Neither those transitions nor repeats consume the prefix.
            if event.action != KeyAction::Press {
                return Ok(false);
            }
            if matches!(
                event.key.as_str(),
                "ShiftLeft"
                    | "ShiftRight"
                    | "ControlLeft"
                    | "ControlRight"
                    | "AltLeft"
                    | "AltRight"
                    | "MetaLeft"
                    | "MetaRight"
                    | "SuperLeft"
                    | "SuperRight"
                    | "HyperLeft"
                    | "HyperRight"
                    | "CapsLock"
                    | "NumLock"
                    | "ScrollLock"
            ) {
                if !self.held.contains_key(&event.key) {
                    self.state.suppressed.insert(event.key);
                }
                return Ok(false);
            }
        }
        // Other prefix commands consume their key lifecycle before checking permissions.
        if self.state.prefix
            && crate::keyguide::lookup(crate::keyguide::Context::CommandPrefix, &event)
                == Some(crate::keyguide::Action::ShowDiagnostics)
        {
            self.state.prefix = false;
            self.state.suppressed.insert(event.key);
            if let Some(id) = self.latest_diagnostic() {
                self.open_diagnostic(id)?;
            } else {
                self.notify("No diagnostics to show".into());
            }
            return Ok(false);
        }
        self.validate_sidebar_resize(size);
        if matches!(
            self.pointer_capture,
            Some(PointerCapture::SidebarResize { .. })
        ) {
            if event.key == "Escape" {
                self.pointer_capture = Some(PointerCapture::Ui);
            }
            if !self.held.contains_key(&event.key) {
                self.state.suppressed.insert(event.key);
            }
            return Ok(false);
        }
        if self.clipboard_prompt_open() {
            use crate::keyguide::{self, Action, Context};
            self.state.suppressed.insert(event.key.clone());
            match keyguide::lookup(Context::ClipboardConsent, &event) {
                Some(Action::AllowClipboard) => self.choose_clipboard(Choice::Affirm)?,
                Some(Action::DenyClipboard) => self.choose_clipboard(Choice::Cancel)?,
                Some(Action::CycleChoice) => self.consent.as_mut().unwrap().choices.cycle(),
                Some(Action::ActivateChoice) => {
                    let choice = self.consent.as_ref().unwrap().choices.selected();
                    self.choose_clipboard(choice)?;
                }
                _ => {}
            }
            if self
                .consent
                .as_ref()
                .is_some_and(|consent| consent.state.allowed)
            {
                self.begin_consent(out)?;
            }
            return Ok(false);
        }
        if self.role_prompt().is_some() {
            use crate::keyguide::{self, Action, Context};
            if self.held.contains_key(&event.key) {
                return Ok(false);
            }
            if self.key_events_report_releases && event.action == KeyAction::Press {
                self.role_keys.insert(event.key.clone());
            }
            use crate::keyguide::{HistoryAction, Navigation};
            if event.action == KeyAction::Press {
                match keyguide::lookup_with(Context::RoleConsent, &event, |action| {
                    !matches!(
                        action,
                        Action::CycleChoice
                            | Action::ActivateChoice
                            | Action::ApproveRole
                            | Action::DenyRole
                    ) || self.roles.choices_actionable()
                }) {
                    Some(Action::Cancel) => self.roles.dismiss(),
                    Some(Action::Navigate(Navigation::Previous)) => self.roles.scroll(-1, false),
                    Some(Action::Navigate(Navigation::Next)) => self.roles.scroll(1, false),
                    Some(Action::History(HistoryAction::PageUp)) => self.roles.scroll(-1, true),
                    Some(Action::History(HistoryAction::PageDown)) => self.roles.scroll(1, true),
                    Some(Action::ApproveRole) => self.decide_role(true),
                    Some(Action::DenyRole) => self.decide_role(false),
                    Some(Action::CycleChoice) => self.roles.choices.cycle(),
                    Some(Action::ActivateChoice) => {
                        self.decide_role(self.roles.choices.selected() == Choice::Affirm);
                    }
                    _ => {}
                }
            }
            return Ok(false);
        }
        if self.state.form.is_some() || self.picker_open() || self.chat.editor_open() {
            if self.state.prefix {
                self.state.prefix = false;
                self.state.suppressed.insert(event.key.clone());
                if self.binding_action(crate::keyguide::Context::CommandPrefix, &event)?
                    == Some(crate::keyguide::Action::ToggleChrome)
                {
                    self.toggle_chrome();
                }
                return Ok(false);
            }
            if event.action == KeyAction::Press && event.key == "KeyB" && event.modifiers & 2 != 0 {
                self.state.prefix = true;
                self.state.suppressed.insert(event.key);
                return Ok(false);
            }
        }
        if self.chat.editor_open() {
            self.state.suppressed.insert(event.key.clone());
            let effect = self.chat.key(&event, self.options.read_only);
            self.chat_effect(effect);
            if !self.chat.editor_open() {
                self.cancel_modal();
            }
            return Ok(false);
        }
        if self.overlays.escape_target() == Some("ui:modal")
            && crate::keyguide::lookup(self.guide_context(), &event)
                == Some(crate::keyguide::Action::Cancel)
        {
            self.state.suppressed.insert(event.key.clone());
            self.cancel_modal();
            return Ok(false);
        }
        if self.state.form.is_some() {
            use crate::keyguide::{self, Action, Context, Navigation};
            self.selection_focus_lost();
            self.state.suppressed.insert(event.key.clone());
            let form = self.state.form.as_ref().unwrap();
            let context = form.context();
            let action = keyguide::lookup_with(context, &event, |action| {
                self.supports_action_at(action, Some(size))
            });
            if action == Some(Action::Cancel) {
                self.cancel_modal();
                return Ok(false);
            }
            if context == Context::Confirmation {
                match action {
                    Some(Action::Submit) => self.choose_form(Choice::Affirm, size),
                    Some(Action::ActivateChoice) => self.choose_form(form.choices.selected(), size),
                    Some(Action::CycleChoice) => self.state.form.as_mut().unwrap().choices.cycle(),
                    _ => {}
                }
                return Ok(false);
            }
            if form.pending.is_some()
                || form.ambiguous
                || (matches!(form.kind, FormKind::StopSession(_)) && form.error.is_some())
            {
                return Ok(false);
            }
            let form_size = self.modal_geometry(size).1.size(size);
            if action == Some(Action::Submit) {
                let accepted = self.state.form.as_mut().is_some_and(|form| {
                    let visible = modal_form::completion_rect(form, form_size).is_some();
                    if !visible {
                        form.fields.clear_explicit_completion();
                    }
                    visible
                        && form.kind.has_directory()
                        && form.fields.accept_completion_for_submit()
                });
                if accepted {
                    if let Some(form) = &mut self.state.form {
                        form.error = None;
                    }
                    self.schedule_path_completion()?;
                } else {
                    self.submit_form(size);
                }
                return Ok(false);
            }
            let mut schedule = false;
            {
                let form = self.state.form.as_mut().unwrap();
                if let Some(Action::Navigate(navigation)) = action {
                    if form.kind.has_directory()
                        && let Some(rect) = modal_form::completion_rect(form, form_size)
                    {
                        let list_size = Size {
                            cols: rect.width,
                            rows: rect.height,
                            ..form_size
                        };
                        if form.fields.navigate_completion(navigation, list_size) {
                            return Ok(false);
                        }
                    }
                    let count = modal_form::selection_count(form, form_size, &self.registry);
                    let last = count.saturating_sub(1);
                    let page = modal_form::page_rows(form, form_size, &self.registry);
                    form.selection = match navigation {
                        Navigation::Previous => form.selection.saturating_sub(1),
                        Navigation::Next => form.selection.saturating_add(1).min(last),
                        Navigation::First => 0,
                        Navigation::Last => last,
                        Navigation::PagePrevious => form.selection.saturating_sub(page),
                        Navigation::PageNext => form.selection.saturating_add(page).min(last),
                    };
                } else if matches!(context, Context::Create | Context::Edit) {
                    let visible = modal_form::completion_rect(form, form_size).is_some();
                    if !visible {
                        form.fields.clear_explicit_completion();
                    }
                    form.error = None;
                    let outcome = form.fields.edit(&event, form.kind.has_directory(), visible);
                    schedule = outcome.directory_changed || outcome.active_changed;
                }
            }
            if schedule {
                self.schedule_path_completion()?;
            }
            return Ok(false);
        }
        if self.recovery.open() {
            let local = self.modal_geometry(size).1.size(size);
            self.state.suppressed.insert(event.key.clone());
            self.recovery_key(&event, local);
            return Ok(false);
        }
        if self.theme_picker.is_some() {
            let local = self.modal_geometry(size).1.size(size);
            let intent = self
                .theme_picker
                .as_mut()
                .unwrap()
                .list
                .handle_key(&event, local);
            self.state.suppressed.insert(event.key.clone());
            self.theme_picker_intent(intent)?;
            return Ok(false);
        }
        if self.finder.is_some() {
            let (_, content) = self.modal_geometry(size);
            let intent = self
                .finder
                .as_mut()
                .unwrap()
                .handle_key(&event, content.size(size));
            self.state.suppressed.insert(event.key.clone());
            self.finder_intent(intent)?;
            return Ok(false);
        }
        if self.search_open()
            && !self.state.prefix
            && !(event.action == KeyAction::Press
                && event.key == "KeyB"
                && event.modifiers & 2 != 0)
            && self.search_key(&event)
        {
            return Ok(false);
        }
        if self.sidebar_key(&event, size)? {
            return Ok(false);
        }
        if event.action == KeyAction::Press && event.key == "KeyB" && event.modifiers & 2 != 0 {
            self.state.suppressed.insert(event.key);
            if self.state.prefix {
                self.state.prefix = false;
                if !self.options.read_only
                    && !self.state.sidebar.active
                    && !self.search_open()
                    && let Some((pane, view)) = self.active()
                {
                    if self.selection_active(&pane) {
                        self.clear_selection(&pane)?;
                    }
                    for action in [KeyAction::Press, KeyAction::Release] {
                        self.enqueue(
                            &pane,
                            PaneRequest::Key {
                                view_id: view.clone(),
                                event: KeyEvent {
                                    key: "KeyB".into(),
                                    modifiers: 2,
                                    text: if action == KeyAction::Press {
                                        "b".into()
                                    } else {
                                        String::new()
                                    },
                                    action,
                                    unshifted_codepoint: 98,
                                },
                            },
                        )?;
                    }
                }
            } else {
                self.state.prefix = true;
            }
            return Ok(false);
        }
        if self.state.prefix {
            if event.action != KeyAction::Press {
                return Ok(false);
            }
            self.state.prefix = false;
            self.state.suppressed.insert(event.key.clone());
            use crate::keyguide::{Action, Context};
            let action = self.binding_action(Context::CommandPrefix, &event)?;
            if !matches!(action, Some(Action::StartSearch | Action::CopySelection)) {
                self.close_search();
            }
            if self.state.sidebar.active
                && let Some(action) = action
                && Self::tree_dispatch_action(action)
            {
                self.emit_tree_action(action, size);
                return Ok(false);
            }
            match action {
                Some(Action::Detach) => return Ok(true),
                Some(Action::ToggleChrome) => self.toggle_chrome(),
                Some(Action::EnterSessions) => self.enter_sessions(),
                Some(Action::OpenThemes) => self.begin_theme_picker(),
                Some(Action::OpenRecovery) => self.begin_recovery(size),
                Some(Action::StartSearch) => self.begin_search()?,
                Some(Action::StartHistory) => self.enter_history(rects)?,
                Some(Action::StartResize) => self.begin_keyboard_resize(size)?,
                Some(Action::CopySelection) => self.copy_focused_selection()?,
                Some(Action::ProjectDetails) => {
                    self.open_form(FormKind::ProjectDetails, String::new())?
                }
                Some(Action::ReopenPane) => self.confirm_reopen()?,
                Some(Action::AttachDisplay) => self.open_display_form(false)?,
                Some(Action::LaunchDisplay) => self.open_display_form(true)?,
                Some(Action::TakeDisplayControl) => self.claim_display_focus(),
                Some(Action::GrantDisplayControl) => self.inspect_display_grant()?,
                Some(Action::SplitHorizontal) => self.spawn(size, Axis::Horizontal)?,
                Some(Action::SplitVertical) => self.spawn(size, Axis::Vertical)?,
                Some(Action::RemovePaneFromLayout) => self.remove_focused()?,
                Some(Action::OpenChat) => {
                    let workspace = self.state.workspace.clone().context("no workspace")?;
                    self.open_chat(workspace, None)?;
                }
                Some(Action::MoveChat) => self.move_chat()?,
                Some(Action::ToggleZoom) => self.toggle_zoom()?,
                Some(Action::PreviousWorkspace) => {
                    self.retire_resize();
                    self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    self.state.cycle_workspace(&self.registry, -1);
                    self.sync_chat();
                    self.activate_layout();
                }
                Some(Action::NextWorkspace) => {
                    self.retire_resize();
                    self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    self.state.cycle_workspace(&self.registry, 1);
                    self.sync_chat();
                    self.activate_layout();
                }
                Some(Action::NextPane) => {
                    self.retire_resize();
                    self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    self.state.cycle_pane(&self.registry);
                    self.select_current_lease();
                }
                Some(Action::MovePane(direction)) => {
                    self.move_directional(direction.key(), size)?
                }
                Some(Action::FocusPane(direction)) => {
                    let layout_rects = self.layout_rects(size);
                    self.directional(direction.key(), &layout_rects);
                }
                Some(Action::Cancel) => {}
                _ => self.notify("Unknown Ctrl-b command; press Ctrl-b for bindings".into()),
            };
            if self.state.form.is_some() {
                self.retire_resize();
                self.selection_focus_lost();
                self.close_search();
            }
            return Ok(false);
        }
        if self.chat_active() {
            self.state.suppressed.insert(event.key.clone());
            if self.state.zoomed()
                && matches!(
                    self.guide_context(),
                    crate::keyguide::Context::Chat
                        | crate::keyguide::Context::ChatInvite
                        | crate::keyguide::Context::ChatAssignment
                )
                && crate::keyguide::lookup(crate::keyguide::Context::Zoomed, &event)
                    == Some(crate::keyguide::Action::ExitZoom)
            {
                return self.toggle_zoom().map(|()| false);
            }
            if self.composer_paste_key(&event) {
                return Ok(false);
            }
            if matches!(self.pointer_capture, Some(PointerCapture::ChatSelection)) {
                self.chat.clear_history_selection();
            }
            let effect = self.chat.key(&event, self.options.read_only);
            self.cancel_paste_for_card_input();
            self.chat_effect(effect);
            if self.chat.editor_open() {
                self.begin_modal();
            }
            return Ok(false);
        }
        if self.selection_key(&event)? {
            return Ok(false);
        }
        if self.history_key(&event, rects)? {
            return Ok(false);
        }
        if self.state.zoomed()
            && crate::keyguide::lookup(self.guide_context(), &event)
                == Some(crate::keyguide::Action::ExitZoom)
        {
            self.state.suppressed.insert(event.key.clone());
            self.toggle_zoom()?;
            return Ok(false);
        }
        if self
            .state
            .focused
            .as_ref()
            .is_some_and(|id| self.graphical_views.contains_key(id))
        {
            if self.options.read_only && event.action == KeyAction::Press {
                self.select_current_lease();
            }
            self.display_key(&event);
            return Ok(false);
        }
        if !self.options.read_only {
            self.notify_focus()?;
            let target = if event.action == KeyAction::Repeat {
                self.held
                    .get(&event.key)
                    .map(|held| (held.pane.clone(), held.view.clone()))
                    .or_else(|| self.active())
            } else {
                self.active()
            };
            if let Some((pane, view)) = target {
                let held = (self.key_events_report_releases && event.action == KeyAction::Press)
                    .then(|| {
                        let mut release = event.clone();
                        release.action = KeyAction::Release;
                        release.modifiers = 0;
                        (
                            event.key.clone(),
                            HeldKey {
                                pane: pane.clone(),
                                view: view.clone(),
                                release,
                                pending: false,
                            },
                        )
                    });
                let focus_view = (event.action == KeyAction::Press
                    && self.application_has_focus()
                    && !self.backgrounded
                    && self
                        .focus_intent
                        .as_ref()
                        .is_none_or(|intent| intent.pane != pane))
                .then(|| view.clone());
                self.enqueue(
                    &pane,
                    PaneRequest::Key {
                        view_id: view,
                        event,
                    },
                )?;
                if let Some((key, target)) = held {
                    self.held.insert(key, target);
                }
                if let Some(view) = focus_view {
                    self.focus_intent = Some(FocusIntent {
                        pane: pane.clone(),
                        pending: false,
                    });
                    self.notified_focus = Some((pane, view));
                }
            }
        } else if event.action == KeyAction::Press {
            self.select_current_lease();
        }
        Ok(false)
    }

    fn open_image_viewer(
        &mut self,
        image: Arc<Image>,
        size: Size,
        button: MouseButton,
    ) -> Result<()> {
        self.last_button = button;
        self.pointer_capture = Some(PointerCapture::Ui);
        if !self.colors.graphics.supported() {
            self.notify("Image viewing requires Kitty graphics support".into());
            return Ok(());
        }
        self.retire_display_inspection();
        self.image_viewer = Some(image_viewer::ImageViewer::new(image));
        self.state.prefix = false;
        self.clear_tree_pointer();
        self.sidebar_resize_hover = false;
        self.update_resize_hover(size, None);
        self.notify_focus()
    }

    fn mouse(
        &mut self,
        mouse: termwiz::input::MouseEvent,
        physical: Option<(MouseButton, MouseAction)>,
        size: Size,
        rects: &[(String, Rect)],
        workspace_hits: &[(TreeTarget, u16)],
        hits: &HitMap,
    ) -> Result<()> {
        self.validate_sidebar_resize(size);
        self.validate_resize(size);
        let button = if mouse.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
            if mouse.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            }
        } else if mouse.mouse_buttons.contains(MouseButtons::HORZ_WHEEL) {
            if mouse.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                MouseButton::WheelLeft
            } else {
                MouseButton::WheelRight
            }
        } else if mouse.mouse_buttons.contains(MouseButtons::LEFT) {
            MouseButton::Left
        } else if mouse.mouse_buttons.contains(MouseButtons::MIDDLE) {
            MouseButton::Middle
        } else if mouse.mouse_buttons.contains(MouseButtons::RIGHT) {
            MouseButton::Right
        } else {
            MouseButton::None
        };
        let wheel = matches!(
            button,
            MouseButton::WheelUp
                | MouseButton::WheelDown
                | MouseButton::WheelLeft
                | MouseButton::WheelRight
        );
        let (event_button, action) = physical.unwrap_or_else(|| {
            let action = if wheel {
                MouseAction::Press
            } else if button == MouseButton::None && self.last_button != MouseButton::None {
                MouseAction::Release
            } else if button == self.last_button {
                MouseAction::Motion
            } else {
                MouseAction::Press
            };
            let event_button = if action == MouseAction::Release {
                self.last_button
            } else {
                button
            };
            (event_button, action)
        });
        let point = (mouse.x, mouse.y);
        self.chat.observe_question_pointer(point);
        if matches!(self.pointer_capture, Some(PointerCapture::Graphical)) {
            if !wheel {
                self.last_button = button;
            }
            if self
                .display_input
                .as_ref()
                .is_some_and(|input| input.pointer_held())
                && let Some(pane) = self.state.focused.clone()
            {
                self.display_pointer(hits, &pane, point, event_button, action, mouse.modifiers);
            }
            if action == MouseAction::Release
                && self
                    .display_input
                    .as_ref()
                    .is_none_or(|input| !input.pointer_held())
            {
                self.pointer_capture = None;
            }
            return Ok(());
        }
        let scene_target = if wheel {
            hits.hit_test_through_blocked(mouse.x, mouse.y, &inline_widget::SURFACES)
        } else {
            hits.hit_test(mouse.x, mouse.y)
        };
        let picker_target = scene_target == Some("ui:chat-picker");
        let chat_target = self.chat.visible()
            && match scene_target {
                Some(CHAT_CELLS | "ui:chat-picker") => true,
                Some(id) if inline_widget::SURFACES.contains(&id) => true,
                Some("ui:resize:edges") => self.chat.divider(point).is_some(),
                _ => false,
            };
        if !chat_target || wheel {
            self.chat.hover_channel(None);
        }
        if matches!(self.pointer_capture, Some(PointerCapture::ChatDivider)) {
            if !wheel {
                self.last_button = button;
                let release = action == MouseAction::Release && event_button == MouseButton::Left;
                if release || action == MouseAction::Motion && button == MouseButton::Left {
                    self.chat.update_divider_drag(point, release);
                }
                if release {
                    self.pointer_capture = None;
                    self.update_resize_hover(size, chat_target.then_some(point));
                }
            }
            return Ok(());
        }
        if matches!(self.pointer_capture, Some(PointerCapture::ChatQuestion)) && !wheel {
            if event_button == MouseButton::Left
                && matches!(action, MouseAction::Motion | MouseAction::Release)
            {
                self.last_button = button;
                if action == MouseAction::Release {
                    self.pointer_capture = None;
                }
                let local = self
                    .chat_rect(size)
                    .filter(|rect| {
                        chat_target
                            && !picker_target
                            && self.chat.geometry() == *rect
                            && rect.contains(mouse.x, mouse.y)
                    })
                    .map(|rect| (mouse.x - rect.x, mouse.y - rect.y));
                let (_, effect) = self
                    .chat
                    .question_pointer(local, action, self.options.read_only);
                self.chat_effect(effect);
            }
            return Ok(());
        }
        if matches!(self.pointer_capture, Some(PointerCapture::ChatSelection)) {
            if !wheel
                && event_button == MouseButton::Left
                && matches!(action, MouseAction::Motion | MouseAction::Release)
            {
                self.last_button = button;
                let release = action == MouseAction::Release;
                if release {
                    self.pointer_capture = None;
                }
                if self.history_selection_owner()
                    && let Some(rect) = self.chat_rect(size)
                {
                    if self
                        .chat
                        .drag_history_selection(rect, size, mouse.x, mouse.y, release)
                    {
                        self.queue_history_copy();
                    }
                } else {
                    self.chat.clear_history_selection();
                }
            }
            return Ok(());
        }
        self.resize_click_pointer(
            mouse.x,
            mouse.y,
            !wheel && matches!(event_button, MouseButton::Left | MouseButton::None),
        );
        self.button_pointer = None;
        if !chat_target {
            self.chat.update_button_pointer(None);
        }
        if !chat_target && action == MouseAction::Release && event_button == MouseButton::Left {
            self.chat.cancel_button_press();
        }
        // A host blur can drop button-up. Swallow it if it arrives, but let
        // a fresh press supersede it without retaining the old overlay owner.
        if !wheel && self.retired_overlay_button == Some(event_button) {
            match action {
                MouseAction::Press => self.retired_overlay_button = None,
                MouseAction::Release => {
                    self.retired_overlay_button = None;
                    if self.last_button == event_button {
                        self.last_button = MouseButton::None;
                    }
                    return Ok(());
                }
                MouseAction::Motion => return Ok(()),
            }
        }
        if !wheel
            && matches!(action, MouseAction::Press | MouseAction::Release)
            && self
                .overlays
                .pointer_button()
                .is_some_and(|owner| owner != event_button)
        {
            return Ok(());
        }
        let primary_release = action == MouseAction::Release && event_button == MouseButton::Left;
        let popover_release = primary_release
            .then(|| self.popover_button.take())
            .flatten();
        let captured = self.pointer_capture.clone();
        // Existing pane, selection, divider and UI gestures retain ownership
        // even when a new toast appears underneath their pointer.
        let phase = if wheel {
            PointerPhase::Wheel
        } else {
            match action {
                MouseAction::Press => PointerPhase::Press,
                MouseAction::Release => PointerPhase::Release,
                MouseAction::Motion => PointerPhase::Motion,
            }
        };
        let toast_route = {
            let mut toasts = self.toasts.lock().unwrap();
            if captured.is_none() || toasts.pointer_captured() {
                toasts.route_pointer(mouse.x, mouse.y, phase, event_button)
            } else {
                toasts.clear_button_hover();
                toast::PointerRoute::Pass
            }
        };
        if !matches!(toast_route, toast::PointerRoute::Pass) {
            self.clear_tree_pointer();
            if let Some(viewer) = &mut self.image_viewer {
                viewer.cancel_button_press();
            }
            self.chat.hover_channel(None);
            if let toast::PointerRoute::Activated(toast) = toast_route {
                let diagnostic = self.diagnostics.lock().unwrap().for_toast(toast);
                self.toasts.lock().unwrap().dismiss(toast);
                if let Some(id) = diagnostic {
                    self.open_diagnostic(id)?;
                }
            }
            if !wheel {
                self.last_button = button;
            }
            // ToastStack owns this physical gesture across session switches;
            // do not leave a session-local UI capture behind on its old App.
            self.sidebar_resize_hover = false;
            self.update_resize_hover(size, None);
            if let toast::PointerRoute::Dismissed(id) = toast_route {
                self.dismiss_harness_hint(id);
            }
            if matches!(
                toast_route,
                toast::PointerRoute::Dismissed(_) | toast::PointerRoute::Activated(_)
            ) {
                self.present_harness_hints(true);
            }
            return Ok(());
        }
        if !self.diagnostic_active()
            && let Some(viewer) = &mut self.image_viewer
        {
            let close = viewer.route_pointer(size, point.0, point.1, phase, event_button);
            if let Some(key) = self.chat.widgets().maximized() {
                let content = image_viewer::ImageViewer::content(size);
                let at = content
                    .contains(point.0, point.1)
                    .then(|| (key, (point.0 - content.x, point.1 - content.y)));
                let widgets = self.chat.widgets();
                widgets.pointer(at);
                match (action, event_button) {
                    (MouseAction::Press, MouseButton::Left) => {
                        at.into_iter().for_each(|at| widgets.press(at));
                    }
                    (MouseAction::Release, MouseButton::Left) => widgets.release(at),
                    _ => {}
                }
            }
            if !wheel {
                self.last_button = button;
                if action == MouseAction::Release {
                    self.pointer_capture = None;
                } else if action == MouseAction::Press {
                    self.pointer_capture = Some(PointerCapture::Ui);
                }
            }
            if close {
                self.close_image_viewer()?;
            }
            self.clear_tree_pointer();
            return Ok(());
        }
        let resize_point = !wheel
            && button == MouseButton::None
            && captured.is_none()
            && !self.sidebar_resize_blocked()
            && !self.state.prefix
            && !self.resize_overlay_blocked(size, mouse.x, mouse.y)
            && hits
                .hit_test(mouse.x, mouse.y)
                .is_some_and(|id| !matches!(id, "ui:modal" | "ui:search" | "ui:window"));
        self.sidebar_resize_hover =
            resize_point && self.sidebar_resize_handle(size, mouse.x, mouse.y);
        self.update_resize_hover(
            size,
            (resize_point && !self.sidebar_resize_hover).then_some((mouse.x, mouse.y)),
        );
        if !wheel {
            self.last_button = button;
            if action == MouseAction::Release {
                self.pointer_capture = None;
            } else if action == MouseAction::Press {
                self.tree_press = None;
                self.pointer_capture = Some(PointerCapture::Ui);
            }
        }
        if let Some(PointerCapture::SidebarResize { offset, .. }) = captured {
            if !wheel {
                self.tree.lock().unwrap().preferred_columns = Some(
                    (i32::from(mouse.x) - offset).clamp(3, i32::from(size.cols.saturating_sub(3)))
                        as u16,
                );
                self.synchronize_tree_focus();
                self.sidebar_resize_hover = action != MouseAction::Release
                    || self.sidebar_resize_handle(size, mouse.x, mouse.y);
            }
            return Ok(());
        }
        if matches!(&captured, Some(PointerCapture::Resize)) {
            if !wheel {
                self.resize_pointer(mouse.x, mouse.y, action == MouseAction::Release)?;
                if action == MouseAction::Release {
                    self.update_resize_hover(size, Some((mouse.x, mouse.y)));
                }
            }
            return Ok(());
        }
        if !wheel && let Some(PointerCapture::Selection(origin)) = &captured {
            if let Some((_, rect)) = rects.iter().find(|(pane, _)| pane == &origin.pane) {
                let action = if action == MouseAction::Release {
                    SelectionAction::Release
                } else {
                    SelectionAction::Drag
                };
                return self.select_pointer(
                    origin.clone(),
                    action,
                    mouse,
                    self.pane_content(*rect),
                );
            }
            self.cancel_selection(&origin.pane, &origin.view);
            return Ok(());
        }
        let origin = if wheel {
            None
        } else {
            match &captured {
                Some(PointerCapture::Pane(origin)) => Some(origin.as_ref()),
                _ => None,
            }
        };
        if origin.is_none()
            && !self.sidebar_resize_blocked()
            && !self.resize_overlay_blocked(size, mouse.x, mouse.y)
            && !matches!(&captured, Some(PointerCapture::Ui))
            && button == MouseButton::Left
            && action == MouseAction::Press
            && hits
                .hit_test(mouse.x, mouse.y)
                .is_some_and(|id| !matches!(id, "ui:modal" | "ui:search" | "ui:window"))
            && (self.begin_sidebar_resize(size, mouse.x, mouse.y)
                || self.chat.divider(point).is_none()
                    && self.begin_divider_resize(size, mouse.x, mouse.y)?)
        {
            self.clear_tree_pointer();
            return Ok(());
        }
        if origin.is_none() {
            let consent_open = self.consent_prompt_open();
            let route = self
                .overlays
                .route_pointer(mouse.x, mouse.y, phase, event_button);
            let inside_sidebar = mouse.x < self.screen_geometry(size).0.width;
            let over_popover = matches!(
                &route,
                PointerRoute::Target {
                    id: crate::popover::SURFACE_ID,
                    ..
                }
            ) && self
                .overlays
                .layer(crate::popover::SURFACE_ID)
                .is_some_and(|layer| layer.covers(mouse.x, mouse.y));
            let preserves_tree_pointer =
                over_popover || (inside_sidebar && matches!(&route, PointerRoute::Pass));
            if !preserves_tree_pointer {
                self.clear_tree_pointer();
            }
            let in_modal = matches!(
                route,
                PointerRoute::Target {
                    id: "ui:modal",
                    content: true
                }
            ) && matches!(scene_target, Some("ui:modal" | "ui:modal:completion"));
            let modal_point = in_modal.then_some(point);
            if self.clipboard_prompt_open() {
                let consent = self.consent.as_mut().unwrap();
                if let Some(choice) =
                    consent
                        .choices
                        .pointer(modal_point, event_button, action, [true; 2])
                {
                    self.choose_clipboard(choice)?;
                }
                if in_modal {
                    return Ok(());
                }
            } else if self.role_prompt().is_some() {
                if in_modal {
                    match event_button {
                        MouseButton::WheelUp => self.roles.scroll(-3, false),
                        MouseButton::WheelDown => self.roles.scroll(3, false),
                        _ => {}
                    }
                }
                if let Some(approve) = self.roles.pointer(modal_point, event_button, action) {
                    self.decide_role(approve);
                }
                if in_modal {
                    return Ok(());
                }
            }
            if !consent_open
                && let Some(form) = self.state.form.as_mut()
                && form.kind.choices().is_some()
            {
                let content = self
                    .overlays
                    .layer("ui:modal")
                    .map(|layer| layer.placement.content)
                    .unwrap_or(Rect {
                        x: 0,
                        y: 0,
                        width: size.cols,
                        height: size.rows,
                    });
                let local = content.size(size);
                let local_point = modal_point.and_then(|(x, y)| {
                    content
                        .contains(x, y)
                        .then_some((x - content.x, y - content.y))
                });
                let enabled = modal_form::choices_enabled(
                    form,
                    local,
                    self.options.read_only,
                    &self.registry,
                );
                if let Some(choice) =
                    form.choices
                        .pointer(local_point, event_button, action, enabled)
                {
                    self.choose_form(choice, size);
                }
                if in_modal {
                    return Ok(());
                }
            }
            let mut accepted_completion = false;
            let mut handled_completion = false;
            if !consent_open
                && let Some((x, y)) = modal_point
                && let Some(content) = self
                    .overlays
                    .layer("ui:modal")
                    .map(|layer| layer.placement.content)
                && let Some(form) = self.state.form.as_mut()
                && form.kind.has_directory()
            {
                let local_size = content.size(size);
                if let Some(list_rect) = modal_form::completion_rect(form, local_size) {
                    let local_x = x.saturating_sub(content.x);
                    let local_y = y.saturating_sub(content.y);
                    if list_rect.contains(local_x, local_y) {
                        handled_completion = true;
                        let event = MouseEvent {
                            x: f32::from(local_x.saturating_sub(list_rect.x)),
                            y: f32::from(local_y.saturating_sub(list_rect.y)),
                            button: event_button,
                            action,
                            modifiers: u16::from(selection::mouse_modifiers(mouse.modifiers)),
                        };
                        let list_size = Size {
                            cols: list_rect.width,
                            rows: list_rect.height,
                            ..local_size
                        };
                        accepted_completion = form.fields.completion_mouse(&event, list_size);
                        if accepted_completion {
                            form.error = None;
                        }
                    }
                }
            }
            if accepted_completion {
                self.schedule_path_completion()?;
            }
            if handled_completion {
                return Ok(());
            }
            if primary_release
                && (consent_open
                    || !matches!(
                        route,
                        PointerRoute::Target {
                            id: "ui:modal",
                            content: true
                        }
                    ))
            {
                if let Some(finder) = &mut self.finder {
                    finder.cancel_copy_press();
                }
                self.recovery.cancel_button_press();
                self.chat.cancel_editor_press();
            }
            match route {
                PointerRoute::Target {
                    id: crate::usage::SURFACE_ID,
                    ..
                } => {
                    if let Some(layout) = self.usage_layout(size) {
                        match event_button {
                            MouseButton::WheelUp => {
                                self.usage.scroll(metric_card::Scroll::Rows(-3), layout)
                            }
                            MouseButton::WheelDown => {
                                self.usage.scroll(metric_card::Scroll::Rows(3), layout)
                            }
                            MouseButton::Left
                                if action == MouseAction::Press && captured.is_none() =>
                            {
                                self.enter_sidebar();
                                self.usage.focused = true;
                                if layout.content_contains(mouse.x, mouse.y) {
                                    self.usage.toggle_details();
                                }
                            }
                            _ => {}
                        }
                    }
                    return Ok(());
                }
                PointerRoute::Dismiss(SIDEBAR_MENU) => {
                    self.close_sidebar_menu();
                    return Ok(());
                }
                PointerRoute::Target {
                    id: SIDEBAR_MENU, ..
                } => {
                    if let Some(layer) = self.overlays.layer(SIDEBAR_MENU)
                        && let Some(menu) = &mut self.sidebar_menu
                    {
                        let body = layer.placement.content;
                        menu.widget.hover(body, mouse.x, mouse.y);
                        if event_button == MouseButton::Left {
                            match action {
                                MouseAction::Press => menu.widget.press(body, mouse.x, mouse.y),
                                MouseAction::Release => {
                                    if let Some(action) =
                                        menu.widget.release(body, mouse.x, mouse.y).copied()
                                    {
                                        self.choose_sidebar_menu(action, size);
                                    }
                                }
                                MouseAction::Motion => {}
                            }
                        }
                    }
                    return Ok(());
                }
                PointerRoute::Dismiss("ui:diagnostics") => {
                    self.close_diagnostic()?;
                    return Ok(());
                }
                PointerRoute::Target {
                    id: "ui:diagnostics",
                    ..
                } => {
                    let navigation = match button {
                        MouseButton::WheelUp => Some(crate::keyguide::Navigation::Previous),
                        MouseButton::WheelDown => Some(crate::keyguide::Navigation::Next),
                        _ => None,
                    };
                    if let Some(navigation) = navigation {
                        self.diagnostic_view
                            .as_mut()
                            .unwrap()
                            .navigate(navigation, 1);
                    }
                    return Ok(());
                }
                PointerRoute::Dismiss("ui:modal") => {
                    self.cancel_modal();
                    return Ok(());
                }
                PointerRoute::Target {
                    id: "ui:modal",
                    content: true,
                } if self.chat.editor_open() && !consent_open => {
                    let rect = self.overlays.layer("ui:modal").unwrap().placement.content;
                    let mut local = mouse;
                    local.x -= rect.x;
                    local.y -= rect.y;
                    let effect =
                        self.chat
                            .editor_mouse(local, action, event_button, self.options.read_only);
                    self.chat_effect(effect);
                    if !self.chat.editor_open() {
                        self.cancel_modal();
                    }
                    return Ok(());
                }
                PointerRoute::Target {
                    id: "ui:modal",
                    content: true,
                } if self.recovery.open() && !consent_open => {
                    let rect = self.overlays.layer("ui:modal").unwrap().placement.content;
                    self.button_pointer = Some(("ui:modal", point));
                    self.recovery_mouse(
                        &MouseEvent {
                            x: f32::from(mouse.x - rect.x),
                            y: f32::from(mouse.y - rect.y),
                            button: event_button,
                            action,
                            modifiers: u16::from(selection::mouse_modifiers(mouse.modifiers)),
                        },
                        rect.size(size),
                    );
                    return Ok(());
                }
                PointerRoute::Target {
                    id: "ui:modal",
                    content: true,
                } if self.theme_picker.is_some() && !consent_open => {
                    let rect = self.overlays.layer("ui:modal").unwrap().placement.content;
                    let event = MouseEvent {
                        x: f32::from(mouse.x - rect.x),
                        y: f32::from(mouse.y - rect.y),
                        button: event_button,
                        action,
                        modifiers: u16::from(selection::mouse_modifiers(mouse.modifiers)),
                    };
                    let intent = self
                        .theme_picker
                        .as_mut()
                        .unwrap()
                        .list
                        .handle_mouse(&event, rect.size(size));
                    self.theme_picker_intent(intent)?;
                    return Ok(());
                }
                PointerRoute::Target {
                    id: "ui:modal",
                    content: true,
                } if self.finder.is_some() && !consent_open => {
                    let rect = self.overlays.layer("ui:modal").unwrap().placement.content;
                    self.button_pointer = Some(("ui:modal", point));
                    let event = MouseEvent {
                        x: f32::from(mouse.x - rect.x),
                        y: f32::from(mouse.y - rect.y),
                        button: event_button,
                        action,
                        modifiers: u16::from(selection::mouse_modifiers(mouse.modifiers)),
                    };
                    let intent = self
                        .finder
                        .as_mut()
                        .unwrap()
                        .handle_mouse(&event, rect.size(size));
                    self.finder_intent(intent)?;
                    return Ok(());
                }
                PointerRoute::Target {
                    id: crate::popover::SURFACE_ID,
                    ..
                } => {
                    self.button_pointer = Some((crate::popover::SURFACE_ID, point));
                    if let Some(armed) = popover_release {
                        use crate::popover::ButtonAction::*;
                        let action = self.popover.release_button(
                            &self.tree.lock().unwrap(),
                            point,
                            armed,
                            !self.options.read_only,
                        );
                        match action {
                            Some(Copy { owner, target }) => self.queue_identity_copy(
                                owner,
                                target,
                                identity_copy::Source::Popover,
                            ),
                            Some(Refresh { owner, target }) => {
                                self.session_action =
                                    Some(SessionAction::CiRefresh { owner, target });
                            }
                            None => {}
                        }
                    } else {
                        match button {
                            MouseButton::WheelUp => self.popover.scroll_by(-3),
                            MouseButton::WheelDown => self.popover.scroll_by(3),
                            MouseButton::Left
                                if action == MouseAction::Press && captured.is_none() =>
                            {
                                self.popover_button = self.popover.button_at(
                                    &self.tree.lock().unwrap(),
                                    point,
                                    !self.options.read_only,
                                );
                            }
                            _ => {}
                        }
                    }
                    return Ok(());
                }
                PointerRoute::Pass => {}
                _ => return Ok(()),
            }
        }
        if matches!(&captured, Some(PointerCapture::Ui)) && !wheel {
            let inside_sidebar = mouse.x < self.screen_geometry(size).0.width;
            if inside_sidebar {
                let target = workspace_hits
                    .iter()
                    .find(|(_, row)| *row == mouse.y)
                    .map(|(target, _)| target);
                let mut tree = self.tree.lock().unwrap();
                tree.pointer_row = Some(mouse.y);
                tree.hover(target);
            } else {
                self.clear_tree_pointer();
            }
            if event_button == MouseButton::Left && action == MouseAction::Release {
                self.chat
                    .update_button_pointer(chat_target.then_some(point));
                if self.chat.pressed_send() && self.composer_edits_waiting() {
                    self.chat.cancel_button_press();
                    self.notify("Finish or cancel the pending paste before sending".into());
                } else if self.composer_paste_remove_file() {
                    self.chat.cancel_button_press();
                } else {
                    let effect = self.chat.release_button(self.options.read_only);
                    self.chat_effect(effect);
                    if self.chat.editor_open() && self.overlays.layer("ui:modal").is_none() {
                        self.begin_modal();
                    }
                }
            } else if action == MouseAction::Motion && chat_target {
                self.chat.update_button_pointer(Some(point));
            }
            if action == MouseAction::Release
                && let Some((target, disclosure)) = self.tree_press.take()
                && mouse.x < self.screen_geometry(size).0.width
                && workspace_hits
                    .iter()
                    .any(|(hit, row)| *row == mouse.y && hit == &target)
            {
                let accepted = {
                    let mut tree = self.tree.lock().unwrap();
                    let target_row = tree
                        .rows
                        .get(tree.scroll + usize::from(mouse.y.saturating_sub(2)));
                    if let Some(row) = target_row.filter(|row| row.target.as_ref() == Some(&target))
                    {
                        let workspace =
                            matches!(&target.node, TreeNode::Native(SidebarTarget::Workspace(_)));
                        let released_disclosure = workspace
                            && (row.icon_column()..row.content_column()).contains(&mouse.x);
                        if disclosure != released_disclosure {
                            false
                        } else if disclosure {
                            tree.toggle_menu_fold(target.clone());
                            false
                        } else {
                            tree.enter();
                            let double = tree.click(target.clone(), Instant::now());
                            if double && !workspace {
                                tree.fold(None);
                            }
                            true
                        }
                    } else {
                        false
                    }
                };
                self.synchronize_tree_focus();
                if accepted {
                    self.session_action = Some(SessionAction::Tree {
                        target,
                        action: crate::keyguide::Action::ActivateSelected,
                        size,
                        preserve_hover: true,
                    });
                }
            }
            return Ok(());
        }
        let modal = self.state.form.is_some()
            || self.chat.editor_open()
            || self.picker_open()
            || self
                .consent
                .as_ref()
                .is_some_and(|consent| !consent.state.allowed && !consent.state.sent);
        if modal && !(origin.is_some() && action == MouseAction::Release) {
            return Ok(());
        }
        if origin.is_none()
            && scene_target
                .is_none_or(|id| matches!(id, "ui:modal" | "ui:search" | "ui:guide" | "ui:window"))
        {
            return Ok(());
        }
        let (sidebar, _) = self.screen_geometry(size);
        if origin.is_none() && mouse.x < sidebar.width {
            self.usage.focused = false;
            let target = workspace_hits
                .iter()
                .find(|(_, row)| *row == mouse.y)
                .map(|(target, _)| target);
            {
                let mut tree = self.tree.lock().unwrap();
                tree.pointer_row = Some(mouse.y);
                tree.hover(target);
                if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown) {
                    tree.scroll_by(if button == MouseButton::WheelUp {
                        -3
                    } else {
                        3
                    });
                }
            }
            if event_button == MouseButton::Right
                && action == MouseAction::Press
                && captured.is_none()
                && !self.resize_capturing()
            {
                self.open_sidebar_menu(target.cloned(), (mouse.x, mouse.y), size);
                return Ok(());
            }
            if event_button == MouseButton::Left
                && action == MouseAction::Press
                && captured.is_none()
            {
                self.tree_press = target.map(|target| {
                    let tree = self.tree.lock().unwrap();
                    let disclosure =
                        matches!(&target.node, TreeNode::Native(SidebarTarget::Workspace(_)))
                            && tree
                                .rows
                                .get(tree.scroll + usize::from(mouse.y.saturating_sub(2)))
                                .is_some_and(|row| {
                                    row.target.as_ref() == Some(target)
                                        && (row.icon_column()..row.content_column())
                                            .contains(&mouse.x)
                                });
                    (target.clone(), disclosure)
                });
            }
            self.synchronize_tree_focus();
            return Ok(());
        }
        if origin.is_none() {
            self.clear_tree_pointer();
        }
        let pick_image = origin.is_none()
            && event_button == MouseButton::Left
            && action == MouseAction::Press
            && mouse.modifiers == Modifiers::ALT;
        let image_at = |area: Rect, frame: &Frame| {
            if !area.contains(mouse.x, mouse.y) {
                return None;
            }
            image_viewer::hit_test(
                frame,
                f32::from(mouse.x - area.x) + 0.5,
                f32::from(mouse.y - area.y) + 0.5,
            )
        };
        if origin.is_none()
            && chat_target
            && let Some(rect) = self.chat_rect(size)
        {
            if self.chat.geometry() == rect && rect.contains(mouse.x, mouse.y) {
                self.chat.update_button_pointer(Some(point));
                if captured.is_none()
                    && matches!(
                        (action, event_button),
                        (MouseAction::Motion, MouseButton::None)
                            | (MouseAction::Press, MouseButton::Left)
                    )
                {
                    self.chat.hover_channel(Some((mouse.x, mouse.y)));
                }
                if !wheel && action == MouseAction::Press {
                    if self.state.sidebar.active {
                        self.leave_sidebar();
                    }
                    if !self.chat_active()
                        && let Some(pane) = self.presented_chat().map(|pane| pane.id.clone())
                    {
                        self.focus(pane);
                    }
                }
                if captured.is_none()
                    && event_button == MouseButton::Left
                    && action == MouseAction::Press
                    && mouse.modifiers.is_empty()
                    && self.chat.press_button()
                {
                    return Ok(());
                }
                if captured.is_none()
                    && !picker_target
                    && event_button == MouseButton::Left
                    && action == MouseAction::Press
                    && mouse.modifiers.is_empty()
                {
                    let local = Some((mouse.x - rect.x, mouse.y - rect.y));
                    let (handled, effect) =
                        self.chat
                            .question_pointer(local, action, self.options.read_only);
                    if handled {
                        self.last_button = button;
                        self.pointer_capture = Some(PointerCapture::ChatQuestion);
                        self.cancel_paste_for_card_input();
                        self.chat_effect(effect);
                        return Ok(());
                    }
                }
                if pick_image
                    && !picker_target
                    && let Some(key) = self.chat.hovered_widget()
                {
                    self.last_button = button;
                    self.pointer_capture = Some(PointerCapture::Ui);
                    self.maximize_widget(key);
                    return Ok(());
                }
                if pick_image
                    && !picker_target
                    && let Some(image) = self.chat.image_at((mouse.x, mouse.y))
                {
                    self.chat.hover_channel(None);
                    return self.open_image_viewer(image, size, button);
                }
                if event_button == MouseButton::Left
                    && action == MouseAction::Press
                    && !picker_target
                    && !self.options.read_only
                    && self.chat.begin_divider_drag(point)
                {
                    self.pointer_capture = Some(PointerCapture::ChatDivider);
                    return Ok(());
                }
                if event_button == MouseButton::Left
                    && action == MouseAction::Press
                    && !picker_target
                    && self.history_selection_owner()
                    && self
                        .chat
                        .begin_history_selection(rect, size, mouse.x, mouse.y)
                {
                    self.chat.blur_questions();
                    self.pointer_capture = Some(PointerCapture::ChatSelection);
                    return Ok(());
                }
                let mut event = mouse;
                event.x -= rect.x;
                event.y -= rect.y;
                if wheel
                    && (self.composer_paste_wheel(&event, event_button)
                        || self.chat.composer_wheel(
                            event.x,
                            event.y,
                            event_button,
                            self.options.read_only,
                        ))
                {
                    return Ok(());
                }
                if wheel || action == MouseAction::Press {
                    if event_button == MouseButton::Left
                        && action == MouseAction::Press
                        && self.composer_paste_complete_mention(event.x, event.y)
                    {
                        return Ok(());
                    }
                    self.chat.redraw();
                    let effect =
                        self.chat
                            .mouse(event, event_button, action, self.options.read_only);
                    self.cancel_paste_for_card_input();
                    self.chat_effect(effect);
                }
            }
            return Ok(());
        }
        let target = if let Some(origin) = origin {
            rects.iter().find(|(pane, _)| *pane == origin.pane)
        } else {
            rects
                .iter()
                .find(|(_, rect)| rect.contains(mouse.x, mouse.y))
        };
        let Some((pane, rect)) = target else {
            return Ok(());
        };
        if origin.is_none() && self.graphical_views.contains_key(pane) {
            if action == MouseAction::Press {
                self.leave_sidebar();
                self.select_pane(pane.clone());
                if self.options.read_only {
                    self.select_current_lease();
                }
            }
            self.display_pointer(hits, pane, point, event_button, action, mouse.modifiers);
            if self
                .display_input
                .as_ref()
                .is_some_and(|input| input.pointer_held())
            {
                self.pointer_capture = Some(PointerCapture::Graphical);
            }
            return Ok(());
        }
        if origin.is_none()
            && action == MouseAction::Motion
            && event_button == MouseButton::None
            && (self.options.read_only
                || self.views.get(pane).is_some_and(|view| {
                    view.metadata.capabilities.native_mouse_reporting
                        && view
                            .frame
                            .as_ref()
                            .is_some_and(|frame| !frame.mouse_reporting)
                }))
        {
            return Ok(());
        }
        if pick_image
            && let Some(frame) = self.views.get(pane).and_then(|view| view.frame.as_ref())
            && let Some(image) = image_at(self.pane_content(*rect), frame)
        {
            return self.open_image_viewer(image, size, button);
        }
        if origin.is_none() && button == MouseButton::Left && action == MouseAction::Press {
            self.leave_sidebar();
            self.focus(pane.clone());
        } else if self.is_chat_pane(pane) {
            return Ok(());
        } else if origin.is_none()
            && action == MouseAction::Press
            && button != MouseButton::None
            && self.pane_content(*rect).contains(mouse.x, mouse.y)
        {
            if self.state.focused.as_ref() == Some(pane) {
                self.select_current_lease();
            } else {
                self.lease_pending.insert(pane.clone());
            }
        }
        self.notify_focus()?;
        if !(self.input_enabled(pane) || origin.is_some() && action == MouseAction::Release) {
            return Ok(());
        }
        let rect = self.pane_content(*rect);
        if rect.width == 0
            || rect.height == 0
            || (origin.is_none() && !rect.contains(mouse.x, mouse.y))
        {
            return Ok(());
        }
        let Some(attached) = self.views.get(pane) else {
            return Ok(());
        };
        if origin.is_some_and(|origin| origin.view != attached.view) {
            return Ok(());
        }
        let Some(frame) = attached.frame.as_ref() else {
            return Ok(());
        };
        let vertical = matches!(button, MouseButton::WheelUp | MouseButton::WheelDown);
        let shifted = mouse.modifiers.contains(Modifiers::SHIFT);
        if vertical
            && (shifted
                || self.search_open() && !frame.alternate_screen
                || attached.metadata.capabilities.native_mouse_reporting
                    && !frame.mouse_reporting
                    && !frame.alternate_screen)
        {
            let delta = if button == MouseButton::WheelUp {
                3
            } else {
                -3
            };
            let enter = shifted || delta > 0 || self.history(pane).is_some();
            return self.scroll_history(pane, delta, enter);
        }
        if !wheel
            && event_button == MouseButton::Left
            && action == MouseAction::Press
            && (shifted
                || self.history(pane).is_some()
                || self.search_open()
                || attached.metadata.capabilities.native_mouse_reporting && !frame.mouse_reporting)
        {
            let origin = Arc::new(PointerOrigin {
                pane: pane.clone(),
                view: attached.view.clone(),
            });
            return self.select_pointer(origin, SelectionAction::Press, mouse, rect);
        }
        // Historical cells cannot start a new application gesture. Complete
        // accepted releases and preserve application-owned wheel reporting.
        if self.options.read_only
            || (self.search_open() && !(origin.is_some() && action == MouseAction::Release))
            || (!wheel
                && self.history(pane).is_some()
                && !(origin.is_some() && action == MouseAction::Release))
            || !self
                .registry
                .panes
                .iter()
                .any(|info| info.id == *pane && info.status == PaneStatus::Running)
        {
            return Ok(());
        }
        // A pinned or asynchronously resizing native pane can be smaller than
        // its client rectangle. Complete captured gestures at the last actual
        // native cell rather than losing their release in the letterbox.
        let cols = if origin.is_some() {
            rect.width.min(frame.size.cols)
        } else {
            rect.width
        };
        let rows = if origin.is_some() {
            rect.height.min(frame.size.rows)
        } else {
            rect.height
        };
        if cols == 0 || rows == 0 {
            return Ok(());
        }
        let col = mouse.x.saturating_sub(rect.x).min(cols - 1);
        let row = mouse.y.saturating_sub(rect.y).min(rows - 1);
        let Some((x, y)) = mouse_position(col, row, rect.size(size), frame.size) else {
            return Ok(());
        };
        let view = &attached.view;
        let modifiers = selection::mouse_modifiers(mouse.modifiers);
        let event = MouseEvent {
            x,
            y,
            button: event_button,
            action,
            modifiers: u16::from(modifiers),
        };
        let deferred = self
            .barrier_target()
            .is_some_and(|(target_pane, target_view)| target_pane == pane && target_view == view);
        if let Err(error) = self.enqueue(
            pane,
            PaneRequest::Mouse {
                view_id: view.clone(),
                event,
            },
        ) {
            if origin.is_some() && action == MouseAction::Release {
                self.escrow_pointer_release(pane, view, event);
            }
            return Err(error);
        }
        if action == MouseAction::Press && frame.mouse_reporting {
            self.lease_pending.remove(pane);
        }
        let pointer = if deferred {
            None
        } else {
            self.pointer_origin(pane, view, event)
        };
        if !wheel && action == MouseAction::Press {
            let origin = pointer.clone().unwrap_or_else(|| {
                Arc::new(PointerOrigin {
                    pane: pane.clone(),
                    view: view.clone(),
                })
            });
            self.pointer_capture = Some(PointerCapture::Pane(origin));
        }
        if let Some(origin) = pointer {
            self.record_pointer(origin, event);
        }
        Ok(())
    }
    fn color_reply(&mut self, response: &[u8]) {
        if self.colors.theme_changed(response) {
            self.color_query_pending = true;
        }
        self.colors.feed(response);
    }

    fn flush_color_query(&mut self, out: &mut impl Write) -> Result<()> {
        if self.color_query_pending {
            out.write_all(&ColorProbe::query())?;
            out.flush()?;
            self.color_query_pending = false;
        }
        Ok(())
    }

    fn reply(
        &mut self,
        response: &[u8],
        out: &mut impl Write,
        terminal: &mut TerminalGuard,
    ) -> Result<()> {
        if let Some(graphics) = response.strip_prefix(b"graphics;") {
            if self.colors.graphics.consume_tagged(response) {
                return Ok(());
            }
            if let Some(status) = graphics.splitn(2, |b| *b == b';').nth(1)
                && status != b"OK"
            {
                bail!(
                    "physical graphics projection rejected: {}",
                    safe_text(&String::from_utf8_lossy(status))
                );
            }
            return Ok(());
        }
        if response.starts_with(b"input-error;") {
            bail!(
                "bounded physical input rejected: {}",
                String::from_utf8_lossy(response)
            );
        }
        if let Some(response) = response.strip_prefix(b"clipboard-cap;") {
            if let Some(status) = std::str::from_utf8(response)?
                .strip_prefix("?5522;")
                .and_then(|s| s.strip_suffix('$'))
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|n| *n <= 4)
            {
                let supported = (1..=3).contains(&status);
                self.enhanced_supported = Some(supported);
                if supported {
                    terminal.observe_enhanced_paste(matches!(status, 1 | 3));
                }
            }
            return Ok(());
        }
        if response.starts_with(b"keyboard;") {
            if !terminal.kitty_keyboard {
                write!(out, "\x1b[>31u")?;
                out.flush()?;
                terminal.kitty_keyboard = true;
            }
            return Ok(());
        }
        if response.starts_with(b"focus;") {
            return self.host_focus_changed(response == b"focus;in");
        }
        let response = terminal.observe_background_reply(response, out)?;
        let response = response.as_ref();
        terminal.theme_reply(response, out)?;
        self.color_reply(response);
        self.device_reply(response)?;
        Ok(())
    }
}

// Runs exclusively on the bounded background pool. Attach starts ineligible:
// a stale or slow initial poll must never acquire hidden size/device authority.
fn attach(
    socket: &Endpoint,
    pane: &str,
    mut spec: ViewSpec,
    defer_activation: bool,
) -> Result<Attached> {
    spec.visible = false;
    spec.interactive = false;
    spec.clipboard = false;
    let request = if defer_activation {
        PaneRequest::AttachDeferred { spec: spec.clone() }
    } else {
        PaneRequest::Attach { spec: spec.clone() }
    };
    let payload = socket.checked(Operation::Pane {
        pane_id: pane.into(),
        request,
    })?;
    let result: AttachResult = serde_json::from_value(payload)
        .map_err(|error| transport::mark_outcome_unknown(error.into()))?;
    let view = result.view_id;
    let held = Arc::new(updates::HeldImages::default());
    let mut pump = match updates::pane(socket, pane, &view, held.clone()) {
        Ok(pump) => pump,
        Err(error) => return Err(detach_failed_attach(socket, pane, &view, error)),
    };
    let snapshot = match pump.initial() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            pump.cancel();
            let error = detach_failed_attach(socket, pane, &view, error);
            drop(pump);
            return Err(error);
        }
    };
    let mut attached = Attached {
        view,
        spec,
        pump,
        metadata: snapshot.metadata.clone(),
        clipboard_id: None,
        frame: None,
        history: false,
        revision: 0,
        images: pane_scene::ViewImages::new(held),
        transports: Vec::new(),
        queued_colors: None,
        retirement_requested: false,
        restore: RestorePhase::Active,
        retirement_policy: RetirementPolicy::Visible,
        retirement_focus_out: false,
        retirement_error: None,
    };
    if let Err(error) = attached.apply(snapshot) {
        attached.pump.cancel();
        let error = detach_failed_attach(socket, pane, &attached.view, error);
        drop(attached);
        return Err(error);
    }
    Ok(attached)
}
fn detach_failed_attach(
    socket: &Endpoint,
    pane: &str,
    view: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    match socket.checked(Operation::Pane {
        pane_id: pane.into(),
        request: PaneRequest::Detach {
            view_id: view.into(),
        },
    }) {
        Ok(_) => error.context(format!(
            "pane {pane} admitted view {view} was detached after initial snapshot failure"
        )),
        Err(cleanup) if transport::shutdown_not_dispatched(&cleanup) => error,
        Err(cleanup) => {
            let unknown =
                transport::outcome_unknown(&error) || transport::outcome_unknown(&cleanup);
            // Neither failure may inherit the other's safe cancellation marker.
            let combined = anyhow::anyhow!(
                "pane {pane} admitted view {view} initial snapshot failed: {error:#}; detach failed: {cleanup:#}"
            );
            if unknown {
                transport::mark_outcome_unknown(combined)
            } else {
                combined
            }
        }
    }
}

impl App {
    fn new(
        socket: Endpoint,
        options: Options,
        spawn_defaults: Option<SpawnDefaults>,
        registry: RegistrySnapshot,
        initial_size: Size,
        runtime: AppRuntime,
    ) -> Self {
        let AppRuntime {
            jobs,
            input,
            state,
            tree,
            toasts,
            diagnostics,
            harness_hints,
        } = runtime;
        let chat = chat::Chat::new(&socket);
        Self {
            socket,
            options,
            spawn_defaults,
            session_action: None,
            namespace: (0, 0),
            tree,
            tree_press: None,
            sidebar_menu: None,
            sidebar_target: None,
            sidebar_backend_available: false,
            sidebar_has_workspace: false,
            backgrounded: false,
            notification_source: None,
            registry,
            state,
            chat,
            usage: crate::usage::State::new(bkpr_protocol::usage::UsageThresholds::default()),
            roles: roles_ui::State::default(),
            widgets_reported: false,
            views: HashMap::new(),
            display_runtime: None,
            graphical_views: HashMap::new(),
            display_input: None,
            physical_display_modifiers: 0,
            display_release_error: Default::default(),
            admitted_display: None,
            pane_feedback: HashMap::new(),
            retiring: Vec::new(),
            retiring_candidates: Vec::new(),
            jobs,
            management: HashMap::new(),
            path_completion: None,
            recent_directories: Vec::new(),
            selection_epoch: 0,
            presentation_epoch: 0,
            modal_epoch: 0,
            external_warning_presented: false,
            responses: Vec::new(),
            held: HashMap::new(),
            role_keys: Default::default(),
            key_events_report_releases: false,
            input,
            input_failures: HashMap::new(),
            view_failures: HashMap::new(),
            consent: None,
            answered: HashMap::new(),
            deferred: RefCell::new(VecDeque::new()),
            paste_offer: None,
            paste_target: None,
            composer_paste: None,
            enhanced_supported: None,
            colors: ColorProbe::default(),
            color_query_pending: false,
            last_button: MouseButton::None,
            pointer_capture: None,
            retired_overlay_button: None,
            sidebar_resize_hover: false,
            pressed_pointers: RefCell::new(Vec::new()),
            terminal_selection: selection::State::default(),
            identity_copy: identity_copy::State::default(),
            button_pointer: None,
            popover_button: None,
            resizing: resizing::State::default(),
            search: search::State::default(),
            finder: None,
            theme: crate::themes::ThemeId::default(),
            theme_picker: None,
            recovery: recovery_ui::State::default(),
            image_viewer: None,
            popover: crate::popover::Popover::new(initial_size),
            overlays: OverlayStack::default(),
            toasts,
            diagnostics,
            harness_hints,
            hint_cards: Vec::new(),
            session_diagnostic: None,
            diagnostic_view: None,
            guide: GuideCache::default(),
            chrome_graphics_enabled: true,
            fancy_chrome_available: false,
            pane_padding: 0,
            chat_collapsed: false,
            notified_focus: None,
            focus_out_pending: HashSet::new(),
            lease_pending: HashSet::new(),
            layout_activation_pending: None,
            focus_intent: None,
            host_focused: true,
        }
    }
}

const INPUT_CHUNK_BYTES: usize = 8192;
const INPUT_TURN_BYTES: usize = 256 * 1024;
const INPUT_TURN_TIME: Duration = Duration::from_millis(4);

/// Everything that ends the event loop's wait, borrowed from its current owners. Terminal
/// input comes first.
fn watched<'fd>(
    input: BorrowedFd<'fd>,
    resize: BorrowedFd<'fd>,
    graphics: BorrowedFd<'fd>,
    sessions: &'fd Coordinator,
    composer_drop: Option<PollFd<'fd>>,
) -> PollSet<'fd> {
    let mut fds = PollSet::new();
    fds.extend([input, resize, graphics].map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN)));
    sessions.append_poll_fds(&mut fds);
    fds.extend(composer_drop);
    fds
}

struct PhysicalInputTurn<'a> {
    buffer: &'a mut [u8; INPUT_CHUNK_BYTES],
    bytes_read: usize,
    deadline: Instant,
    clipboard_only: bool,
    ready: bool,
}

impl<'a> PhysicalInputTurn<'a> {
    /// `ready` says whether the poll that started this turn found terminal input.
    fn new(buffer: &'a mut [u8; INPUT_CHUNK_BYTES], deadline: Instant, ready: bool) -> Self {
        Self {
            buffer,
            bytes_read: 0,
            deadline,
            clipboard_only: true,
            ready,
        }
    }

    fn ready(input: &PollFd<'_>) -> bool {
        input.revents().intersects(PollFlags::IN | PollFlags::HUP)
    }

    fn limit_to_clipboard(&mut self, parts: &[InputPart]) {
        self.clipboard_only = parts
            .iter()
            .all(|part| matches!(part, InputPart::Reply(reply) if reply.starts_with(b"5522;")));
    }

    /// This is the sole terminal reader. Recheck readiness without waiting before
    /// extending a turn; never buffer further device bytes ahead of dispatch or a
    /// ready lifecycle, resize, or completion descriptor. `watched` returns these after
    /// `input` itself.
    fn read<'fd>(
        &mut self,
        input: BorrowedFd<'fd>,
        watched: impl FnOnce() -> PollSet<'fd>,
    ) -> std::io::Result<Option<&[u8]>> {
        let len = (INPUT_TURN_BYTES - self.bytes_read).min(self.buffer.len());
        if len == 0 || !self.ready {
            return Ok(None);
        }
        if self.bytes_read != 0 {
            if !self.clipboard_only || Instant::now() >= self.deadline {
                return Ok(None);
            }
            let mut fds = watched();
            let ready = match poll(&mut fds, Some(Duration::ZERO)) {
                Ok(ready) => ready,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
                Err(error) => return Err(error),
            };
            self.ready = Self::ready(&fds[0]);
            if ready != 1 || !self.ready || Instant::now() >= self.deadline {
                return Ok(None);
            }
        }
        // Use the same descriptor as poll, with no stdio read-ahead outside the budget.
        let n = match rustix::io::read(input, &mut self.buffer[..len]) {
            Ok(n) => n,
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        self.bytes_read += n;
        Ok(Some(&self.buffer[..n]))
    }
}

/// Run the physical terminal until detach, terminal closure or a fatal client error.
///
/// Rejects unsupported clipboard policies before entering terminal mode.
pub fn run_sessions(targets: Vec<crate::SessionTarget>, options: Options) -> Result<()> {
    anyhow::ensure!(
        matches!(options.clipboard_policy.as_str(), "ask" | "allow" | "deny"),
        "clipboard must be ask, allow or deny"
    );
    crate::download_paths::initialize();
    let mut composer_drop = composer_drop::ComposerDrop::default();
    let mut terminal = TerminalGuard::enter()?;
    let initial_size = dimensions()?;
    let cache_root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })
        .map(|path| path.join("bkpr/chrome"));
    let mut graphics = crate::chrome_graphics::ChromeGraphics::new(cache_root)?;
    let (mut resize_read, resize_write) = std::os::unix::net::UnixStream::pair()?;
    resize_read.set_nonblocking(true)?;
    resize_write.set_nonblocking(true)?;
    struct ResizeSignal(signal_hook::SigId);
    impl Drop for ResizeSignal {
        fn drop(&mut self) {
            signal_hook::low_level::unregister(self.0);
        }
    }
    let _resize = ResizeSignal(signal_hook::low_level::pipe::register(
        signal_hook::consts::SIGWINCH,
        resize_write,
    )?);
    let mut sessions = Coordinator::new(targets, options, initial_size)?;
    let shared_tree = std::sync::Arc::clone(&sessions.tree);
    let shared_toasts = std::sync::Arc::clone(&sessions.toasts);
    struct ToastPresentation {
        id: toast::ToastId,
        revision: u64,
        style_revision: u64,
        graphical: bool,
        button_states: [bkpr_tui_framework::button::State; 2],
        button_keys: [Option<bkpr_protocol::ImageKey>; 3],
        outer: Rect,
        body: Rect,
        frame: bkpr_protocol::Frame,
    }
    let stdin = std::io::stdin();
    let mut demux = ReplyDemux::default();
    let mut incoming = VecDeque::new();
    let result = (|| -> Result<()> {
        let mut renderer = Renderer::default();
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, stdout.lock());
        out.write_all(&sessions.app_mut().colors.graphics.begin())?;
        out.flush()?;
        let mut parser = InputParser::new();
        let mut input_buffer = [0; INPUT_CHUNK_BYTES];
        let mut scoped_panes = Vec::<String>::new();
        let mut resource_namespace = None;
        let mut last_input = Instant::now();
        let mut theme = Theme::default();
        let mut ui_palette = crate::themes::Palette::default();
        let mut chat_palette = crate::appearance::ChatPalette::default();
        let mut project_palette = crate::project_colors::ProjectPalette::default();
        let mut chrome_projects = Vec::new();
        let mut chrome_foregrounds = Vec::new();
        let mut working_titles = Vec::new();
        let mut title_animation = SidebarTitleAnimation::new(Instant::now());
        let mut guide_theme = Theme::default();
        let mut usage_theme = Theme::default();
        let mut toast_theme = Theme::default();
        let mut popover_theme = Theme::default();
        let mut chrome_markers = Vec::new();
        let mut marker_sources = Vec::with_capacity(16);
        let mut pane_graphics = Vec::new();
        let mut next_pane_graphics = Vec::new();
        let mut chrome_surface = UiSurface::new(initial_size);
        let mut popup_surface = UiSurface::new(Size {
            cols: 1,
            rows: 1,
            ..initial_size
        });
        let mut completion_surface = UiSurface::new(Size {
            cols: 1,
            rows: 1,
            ..initial_size
        });
        let mut completion_screen: Option<Rect>;
        let mut diagnostic_surface = UiSurface::new(Size {
            cols: 1,
            rows: 1,
            ..initial_size
        });
        let mut diagnostic_effects = graphics_frame(initial_size);
        let mut sidebar_menu_effects = graphics_frame(initial_size);
        let mut window_surface = UiSurface::new(Size {
            cols: 1,
            rows: 1,
            ..initial_size
        });
        let mut guide_surface = popup::Popup::new(initial_size);
        let mut usage_surface = popup::Popup::new(initial_size);
        let mut window_size = None;
        let mut window_roles = Vec::new();
        let mut form_theme = Theme::default();
        let mut menu_theme = Theme::default();
        let mut role_paint = roles_ui::Paint::default();
        let mut search_surface = UiSurface::new(initial_size);
        let mut window_effects = graphics_frame(initial_size);
        let mut popover_effects = graphics_frame(initial_size);
        let mut image_surface = UiSurface::new(initial_size);
        let mut image_effects = graphics_frame(initial_size);
        let mut channel_form_effects = graphics_frame(initial_size);
        let mut channel_choice_surface = UiSurface::new(Size {
            cols: 1,
            rows: 1,
            ..initial_size
        });
        let mut channel_choice_effects = graphics_frame(initial_size);
        let mut chat_button_effects = graphics_frame(initial_size);
        let mut artwork_effects = graphics_frame(initial_size);
        let mut tree_artwork =
            bkpr_tui_framework::CellArtwork::new(initial_size, "ui:chrome", "ui:sidebar:artwork");
        let mut guide_projection = crate::controller::GuideProjection::default();
        let mut toast_effects = graphics_frame(initial_size);
        let mut notice_effects = graphics_frame(initial_size);
        let gutter_frame = graphics_frame(initial_size);
        let mut notice_theme = Theme::default();
        let mut toast_frames: [Option<ToastPresentation>; 3] = std::array::from_fn(|_| None);
        let mut toast_order = [0usize; 3];
        let mut resize_feedback_surface = UiSurface::new(initial_size);
        let mut resize_feedback_regions = Vec::new();
        let mut resize_feedback_style = None;
        let mut placeholders = HashMap::<String, (pane_feedback::NoticeCard, bool)>::new();
        let mut session_notice = pane_feedback::NoticeCard::new(initial_size);
        let stdin = std::io::stdin();
        let mut graphical_transports = Vec::new();
        'ui: loop {
            // UiSurface may retain identical text/theme inputs. Remove the last
            // transient effect before any ordinary styling/layout update.
            title_animation.restore(&mut chrome_surface.frame);
            let size = dimensions()?;
            sessions.tick(size)?;
            if let Some(owner) = composer_drop.owner()
                && owner != sessions.current_owner()
            {
                composer_drop.retire(
                    sessions.composer_drop_app(owner),
                    terminal.drop_device(),
                    &mut out,
                )?;
            }
            sessions.desktop_notifications(&mut terminal, &mut out)?;
            if sessions.should_exit() {
                return Ok(());
            }
            let session_timeout = sessions.timeout(1000);
            let session_timeout =
                terminal
                    .notification_deadline()
                    .map_or(session_timeout, |deadline| {
                        session_timeout.min(
                            deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis()
                                .min(i32::MAX as u128) as i32,
                        )
                    });
            let (attachment, generation) = sessions.namespace();
            let active_owner = sessions.current_owner();
            let composer_wire_active = sessions.composer_paste_wire_active();
            let mut app = sessions.app_mut();
            app.role_activity(terminal.observed_focus(), false);
            app.sync_role_surface()?;
            graphics.drain()?;
            for frame in [
                &mut window_effects,
                &mut popover_effects,
                &mut image_effects,
                &mut diagnostic_effects,
                &mut sidebar_menu_effects,
                &mut artwork_effects,
                &mut toast_effects,
                &mut notice_effects,
            ] {
                frame.size = size;
                frame.images.clear();
                frame.placements.clear();
            }
            tree_artwork.reset(size);
            app.validate_sidebar_resize(size);
            app.validate_resize(size);
            let layout_rects = app.layout_rects(size);
            let zoom_entry = app.zoom_presentation(size);
            let zoomed_rect = zoom_entry.as_ref().map(|(_, rect)| *rect);
            let zoom_rects = zoom_entry.map(|entry| [entry]);
            let rects: &[(String, Rect)] = zoom_rects
                .as_ref()
                .map_or(layout_rects.as_slice(), |entries| &entries[..]);
            app.observe_chat_geometry(rects);
            let chat_pane = app.presented_chat().map(|pane| pane.id.clone());
            let chat_frame = rects
                .iter()
                .find(|(id, _)| Some(id) == chat_pane.as_ref())
                .map(|(_, rect)| *rect);
            let zoom_extra = app
                .state
                .zoom_pane()
                .filter(|pane| !layout_rects.iter().any(|(id, _)| id == *pane));
            let scoped_count = layout_rects.len() + usize::from(zoom_extra.is_some());
            let scoped_ids = || {
                layout_rects
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .chain(zoom_extra)
            };
            if resource_namespace != Some((attachment, generation))
                || scoped_panes.len() != scoped_count
                || scoped_panes
                    .iter()
                    .map(String::as_str)
                    .zip(scoped_ids())
                    .any(|(old, id)| old != id)
            {
                renderer.set_resource_namespace(attachment, generation, scoped_ids());
                scoped_panes.clear();
                scoped_panes.extend(scoped_ids().map(str::to_owned));
                resource_namespace = Some((attachment, generation));
                placeholders.clear();
            }
            ui_palette.update(&app.colors, app.theme);
            let ui_colors = ui_palette.probe();
            app.fancy_chrome_available = ui_colors.graphics.supported()
                && crate::appearance::supports_decoration(ui_colors, size);
            app.pane_padding = if app.chrome_graphics_enabled && app.fancy_chrome_available {
                crate::appearance::FANCY_PANE_PADDING
            } else {
                0
            };
            let chat_rect = chat_frame.map(|outer| app.chat_content(outer));
            app.poll_graphical_views(&mut graphical_transports);
            if chat_rect.is_none() {
                app.chat.widgets().retire_all();
            }
            let fenced = terminal.fenced(Instant::now());
            app.chat
                .poll_widget(&mut graphical_transports, fenced.is_some());
            app.sync_widget_viewer(size)?;
            app.sync_views(
                size,
                &layout_rects,
                rects,
                terminal.observed_focus() != Some(false),
            )?;
            app.poll_views();
            app.notify_focus()?;
            app.sync_pane_feedback(size, rects);
            let search = app.flush_search();
            app.scope_input_result(search)?;
            let tick = app.selection_tick();
            app.scope_input_result(tick)?;
            if !composer_wire_active {
                app.selection_clipboard(&mut out)?;
            }
            app.sync_pane_colors()?;
            let clipboard = app.clipboard(&mut out, composer_wire_active);
            app.scope_input_result(clipboard)?;
            let transfer = app.paste_offer.is_some()
                || app
                    .consent
                    .as_ref()
                    .is_some_and(|consent| consent.state.paste);
            let local = app.sidebar_menu.is_some()
                || app.chat_active()
                || !matches!(
                    app.guide_context(),
                    crate::keyguide::Context::Application | crate::keyguide::Context::Zoomed
                );
            terminal.set_enhanced_paste(
                &mut out,
                transfer
                    || (app.enhanced_supported == Some(true)
                        && !app.options.read_only
                        && app.options.clipboard_policy != "deny"
                        && (!local || app.composer_paste_mode())),
            )?;
            app.validate_resize(size);
            app.flush_resize()?;
            app.refresh_usage_focus();
            app.refresh_guide(size);
            let usage_width = app.usage_area(size).width;
            app.usage.columns(popup::Layout::body_width(usage_width));
            let guide_rows = app.guide_rows(size);
            let preset = app.theme.supported_preset(app.colors.truecolor);
            let previewing_inferred = app.colors.truecolor
                && app.theme == ThemeId::Terminal
                && app.committed_theme() != ThemeId::Terminal;
            let observed_ansi = if preset.is_none() {
                crate::themes::observed_ansi(&app.colors)
            } else {
                None
            };
            crate::appearance::update_region_theme(&mut popover_theme, ui_colors, Region::Panel);
            // One presentation lock; input and Coordinator callbacks run only after release.
            let mut tree = shared_tree.lock().unwrap();
            let sidebar = screen_geometry(size, tree.preferred_columns).0;
            let available = crate::controller::sidebar_content_rows(sidebar, guide_rows);
            tree.viewport(available);
            if let Some(row) = tree.pointer_row {
                let target = row
                    .checked_sub(2)
                    .map(usize::from)
                    .filter(|index| *index < available)
                    .and_then(|index| tree.rows.get(tree.scroll + index))
                    .and_then(|entry| entry.target.clone());
                tree.hover(target.as_ref());
            }
            let role_open = app.role_prompt().is_some();
            if !role_open {
                role_paint.clear();
            }
            let consent_open = app.clipboard_prompt_open() || role_open;
            let tooltip_target = sidebar_popup_target(&tree, app, consent_open);
            let hovered_pane =
                crate::controller::hovered_visible_pane(tree.hover.as_ref(), active_owner, rects);
            crate::appearance::update_theme(&mut theme, ui_colors);
            project_palette.update(ui_colors, tree.project_capacity());
            let popup =
                tooltip_target.map(|target| (target, popover_theme.background(Role::Panel, false)));
            let workspace_hits = paint_tree_chrome(
                &mut chrome_surface,
                &theme,
                size,
                &app.state,
                rects,
                &pane_graphics,
                guide_rows,
                hovered_pane,
                &tree,
                active_owner,
                popup,
                &project_palette,
                &mut chrome_projects,
                &mut working_titles,
                &mut chrome_foregrounds,
                &mut guide_projection,
            );
            chrome_markers.clear();
            marker_sources.clear();
            chrome_surface.frame.images.clear();
            chrome_surface.frame.placements.clear();
            for (_, artwork, col, row) in
                crate::controller::tree_artwork_rows(&tree, size, guide_rows)
            {
                let style =
                    &chrome_surface.frame.rows[usize::from(row)].cells[usize::from(col)].style;
                let source = theme.effective_ink(style);
                if let Some(source) = source
                    && !marker_sources.contains(&source)
                {
                    marker_sources.push(source);
                }
                chrome_markers.push((artwork, col, row, source));
            }
            graphics.set_enabled(app.chrome_graphics_enabled);
            graphics.prepare_tree_guides(&theme);
            graphics.prepare(ui_colors, size, &marker_sources);
            graphics.prepare_panes(size, rects.iter().map(|(_, rect)| *rect));
            app.decorate_pane_chrome(
                &graphics,
                &mut chrome_surface.frame,
                rects,
                size,
                zoomed_rect,
                hovered_pane,
                &mut next_pane_graphics,
            );
            if pane_graphics != next_pane_graphics {
                std::mem::swap(&mut pane_graphics, &mut next_pane_graphics);
                // Readiness is display-list data, not destructive glyph edits.
                // Repaint once on transition before the single physical write.
                paint_tree_chrome(
                    &mut chrome_surface,
                    &theme,
                    size,
                    &app.state,
                    rects,
                    &pane_graphics,
                    guide_rows,
                    hovered_pane,
                    &tree,
                    active_owner,
                    popup,
                    &project_palette,
                    &mut chrome_projects,
                    &mut working_titles,
                    &mut chrome_foregrounds,
                    &mut guide_projection,
                );
            }
            graphics.draw_tree_guides(&guide_projection.rows, &mut tree_artwork);
            for &(artwork, col, row, source) in &chrome_markers {
                graphics.decorate(
                    &mut chrome_surface.frame,
                    &mut artwork_effects,
                    artwork,
                    [col, row],
                    source,
                    u32::from(row) + 1,
                );
            }
            crate::appearance::update_region_theme(&mut notice_theme, ui_colors, Region::Error);
            let has_session_notice = if rects.is_empty()
                && let Some(text) = tree
                    .session(active_owner)
                    .and_then(|session| pane_feedback::NoticeText::session(&session.group))
            {
                let area = screen_geometry(size, tree.preferred_columns).1;
                session_notice.layout(area, size, text);
                session_notice.decorate(&theme, &notice_theme, &graphics, &mut notice_effects, 1);
                true
            } else {
                false
            };
            for (index, (id, rect)) in rects.iter().enumerate() {
                let rect = app.pane_content(*rect);
                let has_frame = app.views.get(id).is_some_and(|view| view.frame.is_some())
                    || app.graphical_scene(id).is_some();
                let Some(text) = app
                    .pane_notice(id, has_frame)
                    .filter(|_| rect.height != 0 && rect.width != 0)
                else {
                    continue;
                };
                if !placeholders.contains_key(id) {
                    placeholders.insert(id.clone(), (pane_feedback::NoticeCard::new(size), false));
                }
                let (card, visible) = placeholders.get_mut(id).unwrap();
                *visible = true;
                card.layout(rect, size, text);
                card.decorate(
                    &theme,
                    &notice_theme,
                    &graphics,
                    &mut notice_effects,
                    1 + index as u32 * 1024,
                );
            }
            placeholders.retain(|_, (_, visible)| std::mem::take(visible));
            if let Some(finder) = &mut app.finder {
                finder.update_registry(&app.registry, tree.project_slots(active_owner), |pane| {
                    app.views.get(pane).and_then(|view| view.live_metadata())
                });
            }
            let regular_modal = consent_open
                || app.state.form.is_some()
                || app.picker_open()
                || app.chat.editor_open();
            let popup =
                regular_modal || app.image_viewer.is_some() || app.diagnostic_view.is_some();
            let placement = (regular_modal && app.image_viewer.is_none()).then(|| {
                if consent_open {
                    let placement = OverlayPlacement::centered(
                        size,
                        size.cols.saturating_sub(4).clamp(1, 82),
                        size.rows.min(app.role_prompt().map_or(6, |prompt| {
                            role_paint.preferred_height(
                                prompt,
                                size.cols.saturating_sub(4).clamp(1, 82).saturating_sub(2),
                            )
                        })),
                    );
                    (placement.outer, placement.content)
                } else {
                    app.modal_geometry(size)
                }
            });
            let picker_cards = if consent_open {
                None
            } else {
                placement.and_then(|(outer, _)| app.picker_sections(outer.size(size)))
            };
            let picker_body = if app.finder.is_some() {
                Region::Finder
            } else {
                Region::Panel
            };
            let mut form_region = None;
            let mut modal_graphical = false;
            let mut channel_choice_rect = None;
            let mut role_presented = None;
            let mut external_warning_visible = false;
            if let Some((outer, _)) = placement
                && let Some(layout) = &picker_cards
            {
                let mut ready = true;
                for (index, &(card, body)) in layout.cards().iter().enumerate() {
                    let absolute = |rect: Rect| Rect {
                        x: outer.x + rect.x,
                        y: outer.y + rect.y,
                        ..rect
                    };
                    ready &= graphics.decorate_region(
                        &mut window_effects,
                        absolute(card),
                        absolute(body),
                        1 + index as u32 * 1024,
                        picker_body.card(index),
                    );
                }
                modal_graphical = ready;
                if !ready {
                    window_effects.images.clear();
                    window_effects.placements.clear();
                }
            }
            if !consent_open
                && let Some((outer, inner)) = placement
                && let Some(form) = &app.state.form
                && outer.width >= 40
                && outer.height >= 8
            {
                let region = match &form.kind {
                    _ if form.error.is_some() => Region::Error,
                    FormKind::RenameWorkspace | FormKind::RenameWindow | FormKind::RenamePane => {
                        Region::Rename
                    }
                    FormKind::CreateWorkspace | FormKind::CreateWindow => Region::Create,
                    FormKind::TerminatePane
                    | FormKind::CloseWorkspace
                    | FormKind::CloseWindow
                    | FormKind::StopSession(_) => Region::Error,
                    _ => Region::Panel,
                };
                form_region = Some(region);
                modal_graphical =
                    graphics.decorate_region(&mut window_effects, outer, inner, 1, region);
                if !modal_graphical {
                    window_effects.images.clear();
                    window_effects.placements.clear();
                }
            }
            app.overlays.resize(size);
            if let Some((outer, content)) = placement {
                let return_focus = app
                    .overlays
                    .layer("ui:modal")
                    .is_none()
                    .then(|| OverlayFocus {
                        workspace: app.state.workspace.clone(),
                        window: app.state.window.clone(),
                        pane: app.state.focused.clone(),
                        sidebar: tree.active,
                        tree_target: tree.cursor.clone(),
                    });
                app.overlays.present(
                    "ui:modal",
                    OverlayPlacement { outer, content },
                    OverlayPolicy {
                        dismiss_on_outside: !consent_open,
                        dismiss_on_escape: !consent_open,
                        ..OverlayPolicy::MODAL
                    },
                    return_focus,
                );
            } else {
                app.overlays.remove("ui:modal");
            }
            popup_surface.frame.images.clear();
            popup_surface.frame.placements.clear();
            completion_screen = None;
            if let Some((outer, inner)) = placement {
                let local = outer.size(size);
                let compact_finder = app
                    .finder
                    .as_ref()
                    .filter(|_| !consent_open && picker_cards.is_none());
                let region_graphical = modal_graphical;
                if !modal_graphical && picker_cards.is_none() && compact_finder.is_none() {
                    modal_graphical = local.cols >= 3
                        && local.rows >= 3
                        && graphics.decorate_window_in_clipped(
                            &mut window_effects,
                            outer,
                            true,
                            1,
                            &[inner],
                        );
                }
                let finder_region = app
                    .finder
                    .as_ref()
                    .filter(|_| !consent_open)
                    .map(|_| Region::Finder);
                let form_palette = if let Some(region) = form_region
                    .filter(|_| region_graphical || !modal_graphical)
                    .or(finder_region)
                {
                    crate::appearance::update_region_theme(&mut form_theme, ui_colors, region);
                    &form_theme
                } else {
                    &theme
                };
                if !modal_graphical {
                    let backdrop = theme.background(Role::Panel, false);
                    let card_backgrounds = picker_cards.as_ref().map(|layout| {
                        crate::appearance::picker_backgrounds(ui_colors, picker_body, layout, true)
                    });
                    let fills = card_backgrounds.map_or_else(
                        || [form_palette.background(Role::Panel, false); 3],
                        |spans| spans.map(|span| span.background),
                    );
                    let rules = compact_finder
                        .map_or([None; 2], |finder| finder.compact_rules(inner.size(size)));
                    let border_key = (
                        local,
                        picker_cards.clone(),
                        fills,
                        backdrop,
                        app.colors.background,
                        app.chrome_graphics_enabled && app.fancy_chrome_available,
                        rules,
                    );
                    if window_size.as_ref() != Some(&border_key) {
                        let rims = fills.map(|fill| app.popup_rim(fill, backdrop));
                        let (mut rows, roles) = if let Some(layout) = &picker_cards {
                            layout.decoration(rims, fills)
                        } else {
                            let roles = if rims[0] == window::PopupRim::Outline {
                                window::theme_spans(local).to_vec()
                            } else {
                                Vec::new()
                            };
                            (rims[0].rows(local, ""), roles)
                        };
                        rows.extend(window::separator_rows(
                            window::content(local),
                            rules.into_iter().flatten(),
                        ));
                        window_roles = roles;
                        window_surface.paint(local, rows, None);
                        window_size = Some(border_key);
                    }
                    window_surface.apply_theme_with_colors(
                        form_palette,
                        Role::Panel,
                        &window_roles,
                        &[],
                        card_backgrounds.as_ref().map_or(&[], |spans| &spans[..]),
                    );
                }
                let local = inner.size(size);
                let pointer = app.button_pointer.and_then(|(id, (x, y))| {
                    (id == "ui:modal" && inner.contains(x, y)).then(|| (x - inner.x, y - inner.y))
                });
                let mut place = graphics.form_control_painter();
                let mut choice_face = |frame: &mut Frame, rect, state, choice: Choice| {
                    place(frame, rect, state, choice.into())
                };
                if role_open {
                    let view = app.roles.view();
                    let (prompt, choices) = app.roles.prompt_choices();
                    role_presented = Some(role_paint.paint(
                        &mut popup_surface,
                        (inner, size),
                        &theme,
                        prompt,
                        view,
                        (choices, &mut choice_face),
                    ));
                } else if consent_open {
                    popup_surface.paint(
                        local,
                        vec![(
                            Rect {
                                x: 0,
                                y: 0,
                                width: local.cols,
                                height: 1,
                            },
                            "Clipboard access requested for this pane".into(),
                            false,
                        )],
                        None,
                    );
                    popup_surface.apply_theme(
                        &theme,
                        Role::Panel,
                        &[RoleSpan {
                            rect: Rect {
                                x: 0,
                                y: 0,
                                width: local.cols,
                                height: 1,
                            },
                            role: Role::Warning,
                        }],
                    );
                    app.consent.as_mut().unwrap().choices.paint(
                        &mut popup_surface.frame,
                        inner,
                        CLIPBOARD_CHOICES,
                        theme.style(Role::Accent),
                        [true; 2],
                        &mut choice_face,
                    );
                } else if let Some(picker) = &mut app.theme_picker {
                    picker.paint(
                        &mut popup_surface,
                        local,
                        &theme,
                        ui_colors,
                        ui_palette.override_supported(),
                    );
                } else if app.recovery.open() {
                    app.recovery.paint(
                        &mut popup_surface,
                        local,
                        &theme,
                        ui_colors,
                        pointer,
                        graphics.button_painter(true),
                    );
                } else if let Some(finder) = &mut app.finder {
                    finder.paint(&mut popup_surface, local);
                    finder.apply_theme(
                        &mut popup_surface,
                        form_palette,
                        ui_colors,
                        &project_palette,
                    );
                    finder.paint_buttons(
                        &mut popup_surface.frame,
                        form_palette,
                        pointer,
                        graphics.button_painter(true),
                    );
                } else if app.chat.editor_open() {
                    for effects in [&mut channel_form_effects, &mut channel_choice_effects] {
                        effects.size = local;
                        effects.images.clear();
                        effects.placements.clear();
                    }
                    channel_choice_rect = app.chat.paint_editor(
                        chat_controls::EditorSurfaces {
                            surface: &mut popup_surface,
                            effects: &mut channel_form_effects,
                            choices: &mut channel_choice_surface,
                            choice_effects: &mut channel_choice_effects,
                        },
                        &theme,
                        app.options.read_only,
                        &graphics,
                    );
                } else if let Some(form) = &mut app.state.form {
                    let complete =
                        {
                            let mut place_form = graphics.form_control_painter();
                            let mut dialog_place =
                            |frame: &mut Frame,
                             rect: Rect,
                             face: bkpr_tui_framework::dialog::Face| match face {
                                bkpr_tui_framework::dialog::Face::Field { focused } => {
                                    place_form(
                                        frame,
                                        rect,
                                        bkpr_tui_framework::button::State::Idle,
                                        crate::chrome_graphics::FormControlFace::Recessed {
                                            focused,
                                        },
                                    )
                                }
                                bkpr_tui_framework::dialog::Face::Choice { state, choice } => {
                                    place_form(
                                        frame,
                                        rect,
                                        state,
                                        crate::chrome_graphics::FormControlFace::from(choice),
                                    )
                                }
                            };
                            modal_form::paint(
                                &mut popup_surface,
                                form_palette,
                                local,
                                form,
                                &app.registry,
                                app.options.read_only,
                                &mut dialog_place,
                            )
                        };
                    external_warning_visible = form.fields.warning.is_some() && complete;
                    if let Some(list_rect) = modal_form::completion_rect(form, local) {
                        let list_size = Size {
                            cols: list_rect.width,
                            rows: list_rect.height,
                            ..size
                        };
                        if completion_surface.frame.size != list_size {
                            completion_surface = UiSurface::new(list_size);
                        }
                        form.fields.paint_completion(
                            &mut completion_surface,
                            list_size,
                            form_palette,
                        );
                        completion_screen = Some(Rect {
                            x: inner.x + list_rect.x,
                            y: inner.y + list_rect.y,
                            width: list_rect.width,
                            height: list_rect.height,
                        });
                    }
                }
            }
            let menu_placement = if placement.is_none() && app.diagnostic_view.is_none() {
                app.sidebar_menu
                    .as_ref()
                    .and_then(|menu| menu.widget.placement(size))
            } else {
                None
            };
            let mut sidebar_menu_graphical = false;
            if let Some(placement) = menu_placement {
                crate::appearance::update_region_theme(&mut menu_theme, ui_colors, Region::Panel);
                sidebar_menu_graphical = graphics.decorate_region(
                    &mut sidebar_menu_effects,
                    placement.outer,
                    placement.content,
                    1,
                    Region::Panel,
                );
                let rim = if sidebar_menu_graphical {
                    window::PopupRim::Outline
                } else {
                    app.sidebar_menu_rim(
                        placement.outer,
                        sidebar.x.saturating_add(sidebar.width),
                        menu_theme.background(Role::Panel, false),
                        theme.background(Role::Base, false),
                        theme.background(Role::Panel, false),
                    )
                };
                app.sidebar_menu
                    .as_mut()
                    .expect("placed sidebar menu")
                    .widget
                    .paint(placement.outer.size(size), &menu_theme, rim);
                app.overlays
                    .present(SIDEBAR_MENU, placement, OverlayPolicy::MODAL, None);
            } else if app.sidebar_menu.is_some() {
                app.close_sidebar_menu();
            }
            if let Some(viewer) = &mut app.diagnostic_view {
                let placement = App::diagnostic_geometry(size);
                let local = placement.outer.size(size);
                if diagnostic_surface.frame.size != local {
                    diagnostic_surface = UiSurface::new(local);
                }
                {
                    let store = app.diagnostics.lock().unwrap();
                    viewer.paint(&mut diagnostic_surface, &theme, store.get(viewer.id));
                }
                let body = window::content(local);
                diagnostic_surface.frame.cursor.x = body.x;
                diagnostic_surface.frame.cursor.y = body.y;
                diagnostic_surface.frame.cursor.visible = false;
                raised_material(
                    &graphics,
                    &mut diagnostic_surface.frame,
                    &mut diagnostic_effects,
                    placement.outer,
                    1,
                    None,
                );
                app.overlays
                    .present("ui:diagnostics", placement, OverlayPolicy::MODAL, None);
            } else {
                app.overlays.remove("ui:diagnostics");
            }
            let item_band = tooltip_target.and_then(|target| {
                let mut rows = workspace_hits
                    .iter()
                    .filter(|(candidate, _)| candidate == target)
                    .map(|(_, row)| *row);
                let first = rows.next()?;
                let last = rows.next_back().unwrap_or(first);
                let sidebar = app.screen_geometry(size).0;
                Some(Rect {
                    x: sidebar.x,
                    y: first,
                    width: sidebar.width,
                    height: last.saturating_sub(first).saturating_add(1),
                })
            });
            let anchor = item_band.map_or(0..0, |item| item.y..item.y + item.height);
            let tooltip = app.popover.paint_tree(
                &tree,
                tooltip_target.filter(|_| item_band.is_some()),
                anchor.clone(),
                sidebar.width,
                size,
            );
            graphics.prepare_joined(
                size,
                tooltip.zip(item_band),
                popover_theme.style(Role::Panel).background,
            );
            let mut popover_graphical = false;
            if let Some(rect) = tooltip {
                if let Some((body, item)) = app.popover.body_rect().zip(item_band) {
                    let glyphs = Rect {
                        x: item.x.saturating_add(1),
                        width: item.width.saturating_sub(
                            if crate::controller::sidebar_scrollbar(&tree, available).is_some() {
                                1
                            } else {
                                2
                            },
                        ),
                        ..item
                    };
                    popover_graphical = graphics.joined_ready()
                        && graphics.decorate_joined(&mut popover_effects, 1, &[body, glyphs]);
                }
                let rim = (!popover_graphical).then_some(window::PopupRim::Outline);
                if app.popover.set_rim(rim) {
                    app.popover
                        .paint_tree(&tree, tooltip_target, anchor, sidebar.width, size);
                }
                app.popover.apply_theme(&popover_theme, &project_palette);
                app.popover.surface.frame.images.clear();
                app.popover.surface.frame.placements.clear();
                let pointer = app
                    .button_pointer
                    .and_then(|(id, point)| (id == crate::popover::SURFACE_ID).then_some(point));
                app.popover.paint_buttons(
                    &popover_theme,
                    pointer,
                    app.popover_button.as_ref(),
                    !app.options.read_only,
                    graphics.button_painter(true),
                );
                app.overlays.present(
                    crate::popover::SURFACE_ID,
                    OverlayPlacement::framed(rect, size),
                    OverlayPolicy::PASSIVE,
                    None,
                );
            } else {
                app.popover_button = None;
                app.overlays.remove(crate::popover::SURFACE_ID);
            }
            chat_palette.update(ui_colors);
            if let Some(viewer) = &app.image_viewer {
                let outer = Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                };
                if image_surface.frame.size != size {
                    image_surface = UiSurface::new(size);
                }
                let mut close = None;
                let mut place = graphics.button_painter(true);
                // A widget keeps the background it has in the chat.
                let theme = if viewer.is_live() {
                    &chat_palette.theme
                } else {
                    &theme
                };
                viewer.paint(&mut image_surface, theme, |rect, state| {
                    close = Some(rect);
                    place(&mut image_effects, rect, state)
                });
                raised_material(
                    &graphics,
                    &mut image_surface.frame,
                    &mut image_effects,
                    outer,
                    65,
                    close,
                );
                app.overlays.present(
                    "ui:image-viewer",
                    OverlayPlacement::framed(outer, size),
                    OverlayPolicy::MODAL,
                    None,
                );
            } else {
                app.overlays.remove("ui:image-viewer");
                image_surface.frame.images.clear();
                image_surface.frame.placements.clear();
            }
            if let Some(layout) = app.usage_layout(size) {
                app.usage.update_icon_palette(ui_colors);
                app.usage.tick(layout, Instant::now());
                crate::appearance::update_guide_theme(&mut usage_theme, ui_colors, None);
                usage_surface.metrics(
                    &graphics.popup_context(&usage_theme, size, None),
                    layout,
                    app.usage.revision(),
                    app.usage.rows(),
                );
                app.overlays.present(
                    crate::usage::SURFACE_ID,
                    layout.popup().placement(),
                    OverlayPolicy::COMPANION,
                    None,
                );
            } else {
                app.overlays.remove(crate::usage::SURFACE_ID);
                app.usage.focused = false;
            }
            if let Some(rect) = app.guide_geometry(size) {
                let accent = app.guide_accent();
                crate::appearance::update_guide_theme(&mut guide_theme, ui_colors, accent);
                let layout =
                    popup::Layout::new(rect).expect("guide geometry admitted the complete popup");
                guide_surface.text(
                    &graphics.popup_context(&guide_theme, size, accent),
                    layout,
                    app.guide.revision,
                    &app.guide.content.expanded,
                    &app.guide.content.expanded_roles,
                );
                app.overlays.present(
                    "ui:guide",
                    layout.placement(),
                    OverlayPolicy::COMPANION,
                    None,
                );
            } else {
                app.overlays.remove("ui:guide");
            }
            let search_rect = rects
                .iter()
                .find(|(id, _)| app.state.focused.as_ref() == Some(id))
                .map(|(_, rect)| {
                    let body = content(*rect);
                    let bottom = rect.y + rect.height.saturating_sub(1);
                    Rect {
                        x: rect.x,
                        y: if body.y + body.height <= bottom {
                            bottom
                        } else {
                            rect.y
                        },
                        width: rect.width,
                        height: u16::from(rect.height > 1),
                    }
                });
            let search_query = search_rect.and_then(|rect| {
                if rect.height > 0 {
                    app.search_overlay(&mut search_surface, rect.size(size))
                } else {
                    None
                }
            });
            let searching = search_query.is_some();
            app.theme_search(&mut search_surface, &theme, search_query);
            let sidebar_active = tree.active;
            drop(tree);
            let expired = shared_toasts.lock().unwrap().expire(Instant::now());
            if expired {
                app.present_harness_hints(true);
            }
            let mut toasts = shared_toasts.lock().unwrap();
            crate::appearance::update_theme(&mut toast_theme, ui_colors);
            toasts.paint(
                size,
                toast::ToastLayout {
                    max_width: 72,
                    top_margin: 1,
                    side_margin: 2,
                    gap: 1,
                    max_lines: 5,
                },
                &toast_theme,
                window::PopupRim::Outline,
                |slot, outer, body| {
                    outer.width >= 3
                        && outer.height >= 3
                        && graphics.decorate_window_in_clipped(
                            &mut toast_effects,
                            outer,
                            true,
                            1 + slot as u32 * 64,
                            &[body],
                        )
                },
            );
            let mut toast_count = 0;
            let mut visible_toasts = [false; 3];
            let button_keys = graphics.button_keys();
            for card in toasts.cards() {
                let retained = &mut toast_frames[card.slot];
                let button_states = toasts.button_states(card);
                let unchanged = retained.as_ref().is_some_and(|cached| {
                    cached.id == card.id
                        && cached.revision == card.revision()
                        && cached.frame.size == card.surface.frame.size
                        && cached.graphical == card.graphical
                        && cached.style_revision == toast_theme.revision()
                        && cached.button_states == button_states
                        && cached.button_keys == button_keys
                });
                if !unchanged {
                    let mut frame = card.surface.frame.clone();
                    if button_keys.iter().any(Option::is_some) {
                        toasts.paint_buttons(
                            card,
                            &mut frame,
                            &toast_theme,
                            graphics.button_painter(true),
                        );
                    }
                    *retained = Some(ToastPresentation {
                        id: card.id,
                        revision: card.revision(),
                        style_revision: toast_theme.revision(),
                        graphical: card.graphical,
                        button_states,
                        button_keys,
                        outer: card.outer,
                        body: card.body,
                        frame,
                    });
                }
                let cached = retained.as_mut().expect("visible toast presentation");
                cached.outer = card.outer;
                cached.body = card.body;
                visible_toasts[card.slot] = true;
                toast_order[toast_count] = card.slot;
                toast_count += 1;
            }
            for (cached, visible) in toast_frames.iter_mut().zip(visible_toasts) {
                if !visible {
                    *cached = None;
                }
            }
            drop(toasts);
            app.settle_harness_hints();
            let faint_background = popup
                && (consent_open || app.theme_picker.is_none())
                && crate::appearance::MODAL_BACKGROUND_FAINT;
            // The application chooses the matte; the framework owns its physical
            // lifetime. Prepared requests alone are not visible pane materials.
            let background = if app.chrome_graphics_enabled
                && !pane_graphics.is_empty()
                && app.colors.truecolor
                && app.colors.foreground.is_some()
            {
                match (app.colors.background, theme.background(Role::Base, false)) {
                    (Some(original), ColorSource::Rgb(matte)) => {
                        Some(TerminalBackground { original, matte })
                    }
                    _ => None,
                }
            } else {
                None
            };
            terminal.set_background(&mut out, background)?;
            app.paint_pane_feedback(size, rects, &theme);
            let chat_focused = app.host_focused
                && app.chat_active()
                && !searching
                && !sidebar_active
                && !popup
                && !app.state.prefix
                && app.sidebar_menu.is_none();
            if let Some(chat_rect) = chat_rect {
                let covered = app
                    .image_viewer
                    .as_ref()
                    .is_some_and(|viewer| !viewer.is_live());
                if app.chat.widgets().set_covered(covered) {
                    app.chat.redraw();
                }
                app.chat.paint(
                    chat_rect,
                    size,
                    &chat_palette.theme,
                    app.options.read_only,
                    ui_colors.graphics.supported(),
                    chat_focused,
                    chat_palette.backgrounds,
                );
                let ready = graphics.decorate_chat_panes(
                    &mut chrome_surface.frame,
                    chat_rect,
                    app.chat.inlays(),
                    PANE_PLACEMENT_BASE + (rects.len() as u32 + 1) * 128,
                    app.chat.decoration_cutouts(),
                );
                app.chat.set_graphical_inlays(ready, &chat_palette.theme);
                app.chat
                    .paint_buttons(&mut chat_button_effects, &chat_palette.theme, &graphics);
                let transports = app.chat.transports();
                if !transports.is_empty() {
                    terminal.register_prepared_transports(&transports);
                }
                app.schedule_chat();
            }
            let feedback_regions = if app.sidebar_resize_blocked() {
                Vec::new()
            } else if app.sidebar_resize_hover
                || matches!(
                    app.pointer_capture,
                    Some(PointerCapture::SidebarResize { .. })
                )
            {
                let sidebar = app.screen_geometry(size).0;
                vec![Rect {
                    x: sidebar.width,
                    y: 0,
                    width: u16::from(sidebar.width > 0),
                    height: size.rows,
                }]
            } else {
                app.resize_feedback(size)
            };
            let mut feedback_style = theme.style(Role::Base).clone();
            feedback_style.foreground_source = ColorSource::Palette(6);
            feedback_style.foreground = ui_colors
                .palette
                .get(&6)
                .copied()
                .unwrap_or(feedback_style.foreground);
            if ui_colors.truecolor {
                feedback_style.foreground_source = ColorSource::Rgb(feedback_style.foreground);
            }
            let feedback_resized = resize_feedback_surface.frame.size != size;
            if feedback_resized {
                resize_feedback_surface = UiSurface::new(size);
            }
            if feedback_resized
                || feedback_regions != resize_feedback_regions
                || resize_feedback_style.as_ref() != Some(&feedback_style)
            {
                resize_feedback_surface.frame.foreground = chrome_surface.frame.foreground;
                resize_feedback_surface.frame.background = chrome_surface.frame.background;
                resize_feedback_surface.frame.palette.clear();
                // Only current strips are projected; every cell in them is
                // rewritten, so stale cells outside those clips stay invisible.
                window::paint_edge_feedback(
                    &mut resize_feedback_surface.frame,
                    &feedback_regions,
                    &feedback_style,
                );
                resize_feedback_regions = feedback_regions;
                resize_feedback_style = Some(feedback_style);
            }
            if !composer_wire_active {
                app.history_clipboard(&mut out)?;
            }
            let escape = Duration::from_millis(50).saturating_sub(last_input.elapsed());
            let timeout = if escape.is_zero() {
                1000
            } else {
                escape.as_millis().max(1) as i32
            };
            let timeout = fenced.map_or(timeout, |left| timeout.min(left.as_millis() as i32 + 1));
            let timeout = app.selection_timeout(timeout);
            let timeout = app.pane_feedback_timeout(timeout, Instant::now());
            let timeout = composer_drop.timeout(timeout, Instant::now());
            let timeout = if let Some(layout) = app.usage_layout(size) {
                app.usage.timeout(timeout, layout, Instant::now())
            } else {
                timeout
            };
            let timeout = if incoming.is_empty() {
                app.toast_timeout(timeout.min(session_timeout), Instant::now())
            } else {
                0
            };
            title_animation.capture(
                &chrome_surface.frame,
                &working_titles,
                &theme,
                &project_palette,
                |title| {
                    app.overlays.layers().any(|layer| {
                        layer.policy.modal
                            && title.x
                                < layer
                                    .placement
                                    .outer
                                    .x
                                    .saturating_add(layer.placement.outer.width)
                            && layer.placement.outer.x < title.x.saturating_add(title.width)
                            && title.y
                                < layer
                                    .placement
                                    .outer
                                    .y
                                    .saturating_add(layer.placement.outer.height)
                            && layer.placement.outer.y < title.y.saturating_add(title.height)
                    })
                },
                Instant::now(),
            );
            // Decorative ticks share the current presentation. Keep the original
            // non-animation deadline fixed so clipboard/input/session timers cannot
            // be postponed by an animation, and return on every ready descriptor.
            let presentation_deadline = Instant::now() + Duration::from_millis(timeout as u64);
            // Hand newly received pane images' terminal payloads to the writer (no codec work).
            for view in app.views.values_mut() {
                if !view.transports.is_empty() {
                    terminal.register_prepared_transports(&view.transports);
                    view.transports.clear();
                }
            }
            if !graphical_transports.is_empty() {
                terminal.register_prepared_transports(&graphical_transports);
                graphical_transports.clear();
            }
            let mut large_widgets = app.chat.widgets().take_large();
            let mut hits = None;
            let mut input_ready = false;
            let mut watch_composer_drop = false;
            let hits = loop {
                title_animation.apply(&mut chrome_surface.frame);
                let mut surfaces = vec![Surface {
                    palette: None,
                    id: "ui:chrome",
                    content: SurfaceContent::Cells,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: size.cols,
                        height: size.rows,
                    },
                    frame: &chrome_surface.frame,
                    selection: &[],
                    search: &[],
                    focused: app.host_focused
                        && sidebar_active
                        && !popup
                        && !searching
                        && app.sidebar_menu.is_none(),
                    faint: faint_background,
                }];
                if let Some((chat_rect, outer)) = chat_rect.zip(chat_frame) {
                    let surface = Surface {
                        palette: None,
                        id: CHAT_CELLS,
                        content: SurfaceContent::Cells,
                        rect: chat_rect,
                        frame: &app.chat.surface().frame,
                        selection: app.chat.history_selection_spans(),
                        search: &[],
                        focused: chat_focused,
                        faint: faint_background,
                    };
                    if let Some(gutters) = surface.horizontal_gutters(content(outer), &gutter_frame)
                    {
                        surfaces.extend(gutters);
                    }
                    surfaces.push(surface);
                }
                for (id, outer) in rects {
                    let rect = app.pane_content(*outer);
                    if rect.height == 0 || rect.width == 0 || Some(id) == chat_pane.as_ref() {
                        continue;
                    }
                    if let Some(surface) = app
                        .graphical_scene(id)
                        .and_then(|view| view.surface(id, rect, size, &app.colors))
                    {
                        if let Some(gutters) =
                            surface.horizontal_gutters(content(*outer), &gutter_frame)
                        {
                            surfaces.extend(gutters);
                        }
                        surfaces.push(surface);
                        continue;
                    }
                    let overrides = app
                        .views
                        .get(id)
                        .and_then(|view| view.metadata.color_overrides)
                        .or_else(|| previewing_inferred.then(Default::default));
                    let palette = crate::themes::pane_palette(
                        preset,
                        &app.colors,
                        observed_ansi.as_ref(),
                        overrides,
                    );
                    if let Some(frame) = app.views.get(id).and_then(|v| v.frame.as_ref()) {
                        let surface = Surface {
                            palette,
                            id,
                            content: SurfaceContent::All,
                            rect,
                            frame,
                            selection: app.selection_spans(id),
                            search: app.search_spans(id),
                            faint: faint_background,
                            focused: !popup
                                && app.sidebar_menu.is_none()
                                && !searching
                                && !sidebar_active
                                && app.state.focused.as_ref() == Some(id)
                                && app.input_enabled(id)
                                && app.history(id).is_none()
                                && app
                                    .registry
                                    .panes
                                    .iter()
                                    .any(|p| p.id == *id && p.status == PaneStatus::Running),
                        };
                        if let Some(gutters) =
                            surface.horizontal_gutters(content(*outer), &gutter_frame)
                        {
                            surfaces.extend(gutters);
                        }
                        surfaces.push(surface);
                    }
                    if let Some((card, _)) = placeholders.get(id) {
                        surfaces.push(card.layer("ui:pane:notice", faint_background));
                    } else if let Some(feedback) = app.pane_feedback.get(id)
                        && let Some(rect) = feedback.rect
                    {
                        surfaces.push(Surface {
                            id: "ui:images:feedback",
                            rect,
                            frame: &feedback.surface.frame,
                            // Without a chosen palette, unknown host defaults keep native ink.
                            palette: palette.filter(|_| preset.is_some() || previewing_inferred),
                            content: SurfaceContent::Annotation(Rect {
                                x: 0,
                                y: 0,
                                width: rect.width,
                                height: rect.height,
                            }),
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: faint_background,
                        });
                    }
                }
                if has_session_notice {
                    surfaces.push(session_notice.layer("ui:session:notice", faint_background));
                }
                if !notice_effects.placements.is_empty() {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:notice:graphics",
                        content: SurfaceContent::Graphics,
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: size.cols,
                            height: size.rows,
                        },
                        frame: &notice_effects,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: faint_background,
                    });
                }
                surfaces.push(Surface {
                    palette: None,
                    id: "ui:chrome:graphics",
                    content: SurfaceContent::OptionalGraphics,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: size.cols,
                        height: size.rows,
                    },
                    frame: &chrome_surface.frame,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: faint_background,
                });
                if let Some(rect) = chat_rect
                    && !chat_button_effects.placements.is_empty()
                {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:chat:buttons",
                        content: SurfaceContent::Graphics,
                        rect,
                        frame: &chat_button_effects,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: faint_background,
                    });
                }
                if chat_rect.is_some() {
                    for (rect, id, frame) in app.chat.image_surfaces() {
                        surfaces.push(Surface {
                            palette: None,
                            id,
                            content: SurfaceContent::Graphics,
                            rect,
                            frame,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: faint_background,
                        });
                    }
                    surfaces.extend(
                        app.chat
                            .widget_surfaces(None, &chat_palette.theme, &app.colors)
                            .map(|mut surface| {
                                surface.faint = faint_background;
                                surface
                            }),
                    );
                }
                if chat_rect.is_some()
                    && let Some((rect, frame)) = app.chat.picker_surface()
                {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:chat-picker",
                        content: SurfaceContent::All,
                        rect,
                        frame,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: faint_background,
                    });
                }
                for segment in &resize_feedback_regions {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:resize:edges",
                        content: SurfaceContent::CellsWithUnderlay(*segment),
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: size.cols,
                            height: size.rows,
                        },
                        frame: &resize_feedback_surface.frame,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    });
                }
                // Artwork may extend into the joined item's framing column. Keep
                // it above passive materials, but below modal contents and effects.
                let mut artwork_surface = Some(Surface {
                    palette: None,
                    id: "ui:sidebar:artwork",
                    content: SurfaceContent::Graphics,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: size.cols,
                        height: size.rows,
                    },
                    frame: &artwork_effects,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: faint_background,
                });
                for layer in app.overlays.layers() {
                    if layer.policy.modal
                        && let Some(artwork) = artwork_surface.take()
                    {
                        surfaces.push(artwork);
                    }
                    if layer.id == SIDEBAR_MENU
                        && let Some(frame) = app
                            .sidebar_menu
                            .as_ref()
                            .and_then(|menu| menu.widget.frame())
                    {
                        surfaces.push(Surface {
                            palette: None,
                            id: SIDEBAR_MENU,
                            content: bkpr_tui_framework::context_menu::content(
                                frame.size,
                                sidebar_menu_graphical,
                            ),
                            rect: layer.placement.outer,
                            frame,
                            selection: &[],
                            search: &[],
                            focused: app.host_focused
                                && app.overlays.keyboard_owner() == Some(layer.id),
                            faint: false,
                        });
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:sidebar-menu:graphics",
                            content: SurfaceContent::Graphics,
                            rect: Rect {
                                x: 0,
                                y: 0,
                                width: size.cols,
                                height: size.rows,
                            },
                            frame: &sidebar_menu_effects,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: false,
                        });
                        continue;
                    }
                    if layer.id == "ui:diagnostics" {
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:diagnostics",
                            content: SurfaceContent::All,
                            rect: layer.placement.outer,
                            frame: &diagnostic_surface.frame,
                            selection: &[],
                            search: &[],
                            focused: app.overlays.keyboard_owner() == Some(layer.id),
                            faint: false,
                        });
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:diagnostics:graphics",
                            content: SurfaceContent::Graphics,
                            rect: Rect {
                                x: 0,
                                y: 0,
                                width: size.cols,
                                height: size.rows,
                            },
                            frame: &diagnostic_effects,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: false,
                        });
                        continue;
                    }
                    if layer.id == "ui:image-viewer" {
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:image-viewer",
                            content: SurfaceContent::All,
                            rect: layer.placement.outer,
                            frame: &image_surface.frame,
                            selection: &[],
                            search: &[],
                            focused: true,
                            faint: false,
                        });
                        surfaces.extend(app.chat.widget_surfaces(
                            Some(image_viewer::ImageViewer::content(size)),
                            &chat_palette.theme,
                            &app.colors,
                        ));
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:image-viewer:graphics",
                            content: SurfaceContent::Graphics,
                            rect: layer.placement.outer,
                            frame: &image_effects,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: false,
                        });
                        continue;
                    }
                    if layer.id == "ui:modal"
                        && let Some(layout) = &picker_cards
                    {
                        if !modal_graphical {
                            surfaces.push(Surface {
                                palette: None,
                                id: "ui:window",
                                content: SurfaceContent::All,
                                rect: layer.placement.outer,
                                frame: &window_surface.frame,
                                selection: &[],
                                search: &[],
                                focused: false,
                                faint: false,
                            });
                        }
                        for (index, &(_, body)) in layout.cards().iter().enumerate() {
                            let recovery_detail = (index == 2)
                                .then(|| app.recovery.details(layer.placement.content))
                                .flatten();
                            let (frame, rect, content, focused) =
                                if let Some((frame, rect, focused)) = recovery_detail {
                                    (frame, rect, SurfaceContent::All, focused)
                                } else {
                                    (
                                        &popup_surface.frame,
                                        layer.placement.outer,
                                        SurfaceContent::CellsClipped(body),
                                        index == 0 && app.recovery.list_focused(),
                                    )
                                };
                            surfaces.push(Surface {
                                palette: None,
                                id: ["ui:modal:input", "ui:modal:results", "ui:modal:preview"]
                                    [index],
                                content,
                                rect,
                                frame,
                                selection: &[],
                                search: &[],
                                focused: focused && app.overlays.keyboard_owner() == Some(layer.id),
                                faint: false,
                            });
                        }
                        if !popup_surface.frame.placements.is_empty() {
                            surfaces.push(button_graphics(
                                "ui:finder-buttons",
                                layer.placement.outer,
                                &popup_surface.frame,
                                false,
                            ));
                        }
                    } else if layer.id == crate::popover::SURFACE_ID && popover_graphical {
                        if let Some(rect) = tooltip {
                            // Full cells in the joined contour include the card's
                            // framing column at the bridge, not just its text body.
                            let body = rect;
                            let first = surfaces.len();
                            for span in graphics.joined_opaque_spans() {
                                if span.row < body.y
                                    || span.row >= body.y.saturating_add(body.height).min(size.rows)
                                {
                                    continue;
                                }
                                let left = span.start.max(body.x);
                                let right = span
                                    .end
                                    .min(body.x.saturating_add(body.width))
                                    .min(size.cols);
                                if left >= right {
                                    continue;
                                }
                                let clip = Rect {
                                    x: left - layer.placement.outer.x,
                                    y: span.row - layer.placement.outer.y,
                                    width: right - left,
                                    height: 1,
                                };
                                if surfaces.len() > first
                                    && let Some(last) = surfaces.last_mut()
                                    && let SurfaceContent::CellsClipped(previous) =
                                        &mut last.content
                                    && previous.x == clip.x
                                    && previous.width == clip.width
                                    && previous.y.saturating_add(previous.height) == clip.y
                                {
                                    previous.height += 1;
                                    continue;
                                }
                                surfaces.push(Surface {
                                    palette: None,
                                    id: layer.id,
                                    content: SurfaceContent::CellsClipped(clip),
                                    rect: layer.placement.outer,
                                    frame: &app.popover.surface.frame,
                                    selection: &[],
                                    search: &[],
                                    focused: false,
                                    faint: faint_background,
                                });
                            }
                            if !app.popover.surface.frame.placements.is_empty() {
                                surfaces.push(button_graphics(
                                    "ui:popover-buttons",
                                    rect,
                                    &app.popover.surface.frame,
                                    faint_background,
                                ));
                            }
                        }
                    } else {
                        let (frame, rect, content) = match layer.id {
                            crate::popover::SURFACE_ID => (
                                &app.popover.surface.frame,
                                layer.placement.outer,
                                if app.chrome_graphics_enabled && app.fancy_chrome_available {
                                    SurfaceContent::All
                                } else {
                                    SurfaceContent::AdaptivePopup {
                                        fill: popover_theme.background(Role::Panel, false),
                                        attachment: item_band,
                                    }
                                },
                            ),
                            crate::usage::SURFACE_ID => (
                                usage_surface.frame(),
                                layer.placement.outer,
                                usage_surface.content(),
                            ),
                            "ui:guide" => (
                                guide_surface.frame(),
                                layer.placement.outer,
                                guide_surface.content(),
                            ),
                            "ui:modal" => {
                                if !modal_graphical {
                                    surfaces.push(Surface {
                                        palette: None,
                                        id: "ui:window",
                                        content: SurfaceContent::All,
                                        rect: layer.placement.outer,
                                        frame: &window_surface.frame,
                                        selection: &[],
                                        search: &[],
                                        focused: false,
                                        faint: false,
                                    });
                                }
                                (
                                    &popup_surface.frame,
                                    if consent_open {
                                        layer.placement.content
                                    } else {
                                        app.recovery.list_rect(layer.placement.content)
                                    },
                                    SurfaceContent::All,
                                )
                            }
                            _ => continue,
                        };
                        surfaces.push(Surface {
                            palette: None,
                            id: layer.id,
                            content,
                            rect,
                            frame,
                            selection: &[],
                            search: &[],
                            focused: app.overlays.keyboard_owner() == Some(layer.id)
                                && (layer.id != "ui:modal"
                                    || consent_open
                                    || app.recovery.list_focused()),
                            faint: faint_background
                                && !layer.policy.modal
                                && layer.id != "ui:guide",
                        });
                        if layer.id == "ui:modal"
                            && let Some(rect) = completion_screen
                        {
                            surfaces.push(Surface {
                                palette: None,
                                id: "ui:modal:completion",
                                content: SurfaceContent::All,
                                rect,
                                frame: &completion_surface.frame,
                                selection: &[],
                                search: &[],
                                focused: false,
                                faint: false,
                            });
                        }
                    }
                    if layer.id == "ui:modal"
                        && !consent_open
                        && picker_cards.is_none()
                        && let Some((frame, rect, focused)) =
                            app.recovery.details(layer.placement.content)
                    {
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:recovery:details",
                            content: SurfaceContent::All,
                            rect,
                            frame,
                            selection: &[],
                            search: &[],
                            focused: focused && app.overlays.keyboard_owner() == Some(layer.id),
                            faint: false,
                        });
                    }
                    let local_popup = match layer.id {
                        crate::usage::SURFACE_ID => {
                            Some(("ui:usage:graphics", usage_surface.effects()))
                        }
                        "ui:guide" => Some(("ui:guide:graphics", guide_surface.effects())),
                        _ => None,
                    };
                    if let Some((id, effects)) = local_popup {
                        surfaces.push(button_graphics(
                            id,
                            layer.placement.outer,
                            effects,
                            faint_background,
                        ));
                        continue;
                    }
                    let (effects, effects_id) = match layer.id {
                        crate::popover::SURFACE_ID => (&popover_effects, "ui:popover:graphics"),
                        "ui:modal" => (&window_effects, "ui:modal:graphics"),
                        _ => continue,
                    };
                    surfaces.push(Surface {
                        palette: None,
                        id: effects_id,
                        content: SurfaceContent::Graphics,
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: size.cols,
                            height: size.rows,
                        },
                        frame: effects,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: faint_background && !layer.policy.modal,
                    });
                    if layer.id == "ui:modal"
                        && app.chat.editor_open()
                        && !consent_open
                        && !channel_form_effects.placements.is_empty()
                    {
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:modal:channel-controls",
                            content: SurfaceContent::Graphics,
                            rect: layer.placement.content,
                            frame: &channel_form_effects,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: false,
                        });
                    }
                    if layer.id == "ui:modal"
                        && let Some(rect) = channel_choice_rect
                    {
                        let origin = layer.placement.content;
                        let rect = Rect {
                            x: origin.x + rect.x,
                            y: origin.y + rect.y,
                            ..rect
                        };
                        surfaces.push(Surface {
                            palette: None,
                            id: "ui:modal:channel-choices",
                            content: SurfaceContent::All,
                            rect,
                            frame: &channel_choice_surface.frame,
                            selection: &[],
                            search: &[],
                            focused: false,
                            faint: false,
                        });
                        if !channel_choice_effects.placements.is_empty() {
                            surfaces.push(button_graphics(
                                "ui:modal:channel-choice-rim",
                                origin,
                                &channel_choice_effects,
                                false,
                            ));
                        }
                    }
                }
                if let Some(artwork) = artwork_surface {
                    surfaces.push(artwork);
                }
                if searching && !popup {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:search",
                        content: SurfaceContent::All,
                        rect: search_rect.expect("search overlay has an owning pane footer"),
                        frame: &search_surface.frame,
                        selection: &[],
                        search: &[],
                        focused: true,
                        faint: false,
                    });
                }
                for slot in &toast_order[..toast_count] {
                    let card = toast_frames[*slot]
                        .as_ref()
                        .expect("visible toast presentation");
                    surfaces.push(Surface {
                        palette: None,
                        id: ["ui:toast-1", "ui:toast-2", "ui:toast-3"][*slot],
                        content: if card.graphical {
                            SurfaceContent::CellsClipped(Rect {
                                x: card.body.x - card.outer.x,
                                y: card.body.y - card.outer.y,
                                width: card.body.width,
                                height: card.body.height,
                            })
                        } else {
                            SurfaceContent::All
                        },
                        rect: card.outer,
                        frame: &card.frame,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    });
                    if card.graphical && !card.frame.placements.is_empty() {
                        surfaces.push(button_graphics(
                            [
                                "ui:toast-buttons-1",
                                "ui:toast-buttons-2",
                                "ui:toast-buttons-3",
                            ][*slot],
                            card.outer,
                            &card.frame,
                            false,
                        ));
                    }
                }
                if !toast_effects.placements.is_empty() {
                    surfaces.push(Surface {
                        palette: None,
                        id: "ui:toast:graphics",
                        content: SurfaceContent::Graphics,
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: size.cols,
                            height: size.rows,
                        },
                        frame: &toast_effects,
                        selection: &[],
                        search: &[],
                        focused: false,
                        faint: false,
                    });
                }
                let scene = Scene { size, surfaces };
                graphics.register_uploads(&mut terminal);
                if let Err(error) = renderer.render_with_cell_artwork(
                    &mut out,
                    &scene,
                    &app.colors,
                    &mut terminal,
                    Some(&tree_artwork),
                    chat_rect.map(|_| (CHAT_CELLS, app.chat.scaled_file_icons())),
                ) {
                    if error.is::<bkpr_tui_framework::SceneResourceLimit>()
                        && !chrome_surface.frame.placements.is_empty()
                    {
                        drop(scene);
                        if chat_rect.is_some() {
                            app.chat.set_graphical_inlays(0, &chat_palette.theme);
                        }
                        chrome_surface.frame.images.clear();
                        chrome_surface.frame.placements.clear();
                        pane_graphics.clear();
                        next_pane_graphics.clear();
                        terminal.set_background(&mut out, None)?;
                        let tree = shared_tree.lock().unwrap();
                        let tooltip_target = sidebar_popup_target(&tree, app, consent_open);
                        let popup = tooltip_target
                            .map(|target| (target, popover_theme.background(Role::Panel, false)));
                        let hovered_pane = crate::controller::hovered_visible_pane(
                            tree.hover.as_ref(),
                            active_owner,
                            rects,
                        );
                        let _ = paint_tree_chrome(
                            &mut chrome_surface,
                            &theme,
                            size,
                            &app.state,
                            rects,
                            &pane_graphics,
                            guide_rows,
                            hovered_pane,
                            &tree,
                            active_owner,
                            popup,
                            &project_palette,
                            &mut chrome_projects,
                            &mut working_titles,
                            &mut chrome_foregrounds,
                            &mut guide_projection,
                        );
                        for &(artwork, col, row, _) in &chrome_markers {
                            crate::chrome_graphics::ChromeGraphics::suppress_marker_cells(
                                &mut chrome_surface.frame,
                                artwork,
                                [col, row],
                            );
                        }
                        continue;
                    }
                    return Err(error);
                }
                if std::mem::take(&mut large_widgets) {
                    terminal.fence(&mut out, Instant::now())?;
                }
                for graphical in app.graphical_views.values() {
                    graphical.submitted.set(None);
                }
                let mut submitted = [""; inline_widget::SURFACES.len()];
                for (index, surface) in scene.surfaces.iter().enumerate() {
                    if matches!(surface.content, SurfaceContent::LivePixels(_))
                        && renderer.pixel_view_presented(index)
                        && let Some(slot) = inline_widget::SURFACES
                            .iter()
                            .position(|id| *id == surface.id)
                    {
                        submitted[slot] = inline_widget::SURFACES[slot];
                    }
                    if let SurfaceContent::LivePixels(_) = surface.content
                        && let Some(graphical) = app.graphical_views.get(surface.id)
                        && let Some(view) = graphical.view.as_ref()
                    {
                        view.sync_pressure();
                        if renderer.pixel_view_presented(index)
                            && let (Some(scene), Some(geometry)) = (view.scene(), view.geometry())
                        {
                            graphical.submitted.set(Some((scene.fit(), geometry)));
                        }
                    }
                }
                let ready_hits =
                    (hits.is_none() || renderer.hits_changed()).then(|| renderer.hit_map(&scene));
                app.chat.widgets_submitted(&submitted);
                app.external_warning_presented = external_warning_visible
                    && app.image_viewer.is_none()
                    && !app.diagnostic_active();
                if let Some(ready_hits) = ready_hits {
                    app.settle_display_focus();
                    app.overlays.presented(&ready_hits);
                    hits = Some(ready_hits);
                    if chat_rect.is_some() {
                        app.chat.attend(
                            chat_focused
                                && tooltip.is_none()
                                && terminal.observed_focus() == Some(true),
                            app.options.read_only,
                        );
                        app.schedule_chat();
                    }
                    if composer_drop.present(
                        app,
                        active_owner,
                        hits.as_ref()
                            .filter(|_| chat_rect.is_some() && tooltip.is_none()),
                        terminal.drop_device(),
                        &mut out,
                        Instant::now(),
                    )? {
                        break hits.expect("composer drop changed the draft after rendering");
                    }
                    watch_composer_drop = true;
                }
                app.composer_paths_presented(
                    !consent_open
                        && app.image_viewer.is_none()
                        && !app.diagnostic_active()
                        && matches!(
                            app.state.form.as_ref().map(|form| &form.kind),
                            Some(FormKind::ConfirmClipboardPaths(_))
                        ),
                );
                if let Some(presentation) = role_presented {
                    app.roles.present(presentation);
                } else {
                    app.roles.mark_presented(false);
                }
                let timeout = title_animation.timeout(presentation_deadline, Instant::now());
                let timeout = Duration::from_millis(timeout as u64);
                let mut fds = watched(
                    stdin.as_fd(),
                    resize_read.as_fd(),
                    graphics.wake_fd(),
                    &sessions,
                    composer_drop.poll().filter(|_| watch_composer_drop),
                );
                let timed_out = match poll(&mut fds, Some(timeout)) {
                    Ok(ready) => ready == 0,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => false,
                    Err(error) => return Err(error.into()),
                };
                input_ready = PhysicalInputTurn::ready(&fds[0]);
                drop(fds);
                app = sessions.app_mut();
                let now = Instant::now();
                if timed_out && now < presentation_deadline && title_animation.clock.advance(now) {
                    continue;
                }
                break hits.expect("the first presentation determines hit geometry");
            };
            let mut resized = [0u8; 64];
            let mut geometry_changed = false;
            while matches!(resize_read.read(&mut resized),Ok(n)if n>0) {
                geometry_changed = true;
            }
            let input_size = if geometry_changed {
                dimensions()?
            } else {
                size
            };
            if geometry_changed {
                if size != input_size {
                    app.external_warning_presented = false;
                    app.invalidate_display_submission();
                    if terminal.observed_focus() != Some(false) {
                        app.activate_layout();
                    }
                }
                composer_drop.retire(Some(app), terminal.drop_device(), &mut out)?;
                app.roles.mark_presented(false);
                app.composer_paths_presented(false);
                app.cancel_button_presses();
                app.retire_resize();
                app.chat.clear_history_selection();
                app.validate_sidebar_resize(input_size);
                app.clear_resize_hover();
                app.sidebar_resize_hover = false;
            }
            let resized_rects = (input_size != size).then(|| app.rects(input_size));
            if let Some(rects) = &resized_rects {
                app.observe_chat_geometry(rects);
            }
            let input_rects = resized_rects.as_deref().unwrap_or(rects);
            if !input_ready {
                let parts = if last_input.elapsed() > Duration::from_millis(50) {
                    vec![InputPart::Keys(demux.flush_escape())]
                } else {
                    Vec::new()
                };
                incoming.extend(decode_input(&mut parser, parts, false));
            }
            let mut input_turn = PhysicalInputTurn::new(
                &mut input_buffer,
                presentation_deadline.min(Instant::now() + INPUT_TURN_TIME),
                input_ready,
            );
            loop {
                let Some(event) = incoming.pop_front() else {
                    let bytes = input_turn.read(stdin.as_fd(), || {
                        watched(
                            stdin.as_fd(),
                            resize_read.as_fd(),
                            graphics.wake_fd(),
                            &sessions,
                            composer_drop.poll().filter(|_| watch_composer_drop),
                        )
                    })?;
                    let Some(bytes) = bytes else {
                        break;
                    };
                    if bytes.is_empty() {
                        break 'ui;
                    }
                    last_input = Instant::now();
                    let parts = demux.feed(bytes);
                    input_turn.limit_to_clipboard(&parts);
                    incoming.extend(decode_input(&mut parser, parts, true));
                    continue;
                };
                if let ClientEvent::Reply(response) = &event {
                    if terminal.observe_scaled_text_reply(response, Instant::now()) {
                        continue;
                    }
                    if bkpr_tui_framework::dnd::Device::routed(response) {
                        let device = terminal.drop_device();
                        if let Some(event) = device.reply(response) {
                            if let Some(owner) = composer_drop.owner()
                                && owner != sessions.current_owner()
                            {
                                composer_drop.retire(
                                    sessions.composer_drop_app(owner),
                                    device,
                                    &mut out,
                                )?;
                            } else {
                                composer_drop.event(
                                    sessions.app_mut(),
                                    event,
                                    &hits,
                                    device,
                                    &mut out,
                                )?;
                            }
                        }
                        continue;
                    }
                    if let Some(focused) = terminal.observe_focus_reply(response) {
                        sessions.app_mut().role_activity(Some(focused), false);
                    }
                    if response.starts_with(b"notification;") {
                        if sessions.notification_reply(
                            response,
                            &mut terminal,
                            &mut out,
                            input_size,
                        )? {
                            break;
                        }
                        continue;
                    }
                }
                if sessions.route_release(&event, input_size)? {
                    continue;
                }
                if let ClientEvent::Reply(response) = &event
                    && sessions.route_device_reply(response, &mut out)?
                {
                    continue;
                }
                let app = sessions.app_mut();
                let presentation_before = (
                    app.presentation_epoch,
                    app.state.sidebar.active,
                    app.chat_active(),
                    app.state.form.is_some(),
                    app.sidebar_menu.is_some(),
                );
                match event {
                    ClientEvent::Reply(response) => {
                        if let Some(key) = response.strip_prefix(b"key;") {
                            app.key_events_report_releases = true;
                            let key = kitty_key(key)?;
                            if key.action == KeyAction::Press {
                                app.role_activity(terminal.observed_focus(), true);
                                if key.key == "Escape" && composer_drop.has_gesture() {
                                    composer_drop.retire(
                                        Some(app),
                                        terminal.drop_device(),
                                        &mut out,
                                    )?;
                                }
                            }
                            if app.dispatch_key(key, &mut out, input_size, input_rects)? {
                                return Ok(());
                            }
                        } else {
                            let result = app.reply(&response, &mut out, &mut terminal);
                            app.scope_input_result(result)?;
                        }
                    }
                    ClientEvent::Legacy(InputEvent::Key(key)) => {
                        app.key_events_report_releases = false;
                        let key = key_event(key);
                        if key.action == KeyAction::Press {
                            app.role_activity(terminal.observed_focus(), true);
                            if key.key == "Escape" && composer_drop.has_gesture() {
                                composer_drop.retire(
                                    Some(app),
                                    terminal.drop_device(),
                                    &mut out,
                                )?;
                            }
                        }
                        if app.dispatch_key(key, &mut out, input_size, input_rects)? {
                            return Ok(());
                        }
                    }
                    ClientEvent::Legacy(InputEvent::Paste(text))
                        if !app.resize_capturing() && app.sidebar_menu.is_none() =>
                    {
                        app.role_activity(terminal.observed_focus(), true);
                        let result = app.bracketed_paste(text);
                        app.scope_input_result(result)?;
                    }
                    event @ (ClientEvent::Legacy(InputEvent::Mouse(_))
                    | ClientEvent::Mouse { .. }) => {
                        let (mouse, physical) = match event {
                            ClientEvent::Legacy(InputEvent::Mouse(mouse)) => (mouse, None),
                            ClientEvent::Mouse {
                                event,
                                button,
                                action,
                            } => (event, Some((button, action))),
                            _ => unreachable!("matched mouse event"),
                        };
                        if physical.is_some_and(|(_, action)| action == MouseAction::Press)
                            || physical.is_none() && !mouse.mouse_buttons.is_empty()
                        {
                            app.role_activity(terminal.observed_focus(), true);
                        }
                        if let Err(error) = app.mouse(
                            mouse,
                            physical,
                            input_size,
                            input_rects,
                            &workspace_hits,
                            &hits,
                        ) {
                            if error.downcast_ref::<updates::InputRejected>().is_some() {
                                app.scope_input_result(Err(error))?;
                            } else {
                                app.notify(format!("{error:#}"));
                            }
                        }
                    }
                    _ => {}
                }
                if app.session_action.is_some()
                    || presentation_before
                        != (
                            app.presentation_epoch,
                            app.state.sidebar.active,
                            app.chat_active(),
                            app.state.form.is_some(),
                            app.sidebar_menu.is_some(),
                        )
                {
                    break;
                }
            }
            let app = sessions.app_mut();
            if app.color_query_pending {
                terminal.prepare_background_query();
            }
            app.flush_color_query(&mut out)?;
        }
        Ok(())
    })();
    // The only way out of the loop, after an error too.
    terminal.finish_fence(stdin.as_fd(), &mut demux, incoming);
    drop(terminal);
    result.and(sessions.finish())
}

fn finish_chat_write(
    chat: &mut chat::Chat,
    completion: jobs::Completion<Background>,
) -> Result<()> {
    let file_action = chat.is_file_action(&completion.key);
    if !file_action && !chat.is_shutdown_write(&completion.key) {
        return Ok(());
    }
    let result = completion.result.and_then(|value| match value {
        Background::Chat(result) => *result,
        _ => bail!("chat job returned an unrelated completion"),
    });
    if file_action && !result.as_ref().is_err_and(transport::outcome_unknown) {
        return Ok(());
    }
    match chat.complete(&completion.key, result) {
        Some(chat::Feedback::Failure {
            summary,
            error,
            unknown_summary,
        }) => {
            if transport::outcome_unknown(&error) {
                Err(error.context(unknown_summary.map_or(summary, std::borrow::Cow::Borrowed)))
            } else {
                Err(anyhow::anyhow!("{summary} {error:#}"))
            }
        }
        Some(chat::Feedback::Toast(_)) | None => Ok(()),
    }
}

fn unresolved_chat_send(chat: &chat::Chat) -> Result<()> {
    anyhow::ensure!(
        !chat.has_unknown_send(),
        "A channel post may have been committed without a receipt. Check channel history before resending."
    );
    anyhow::ensure!(
        !chat.has_unknown_question(),
        "A question response may have been committed without a receipt. Check the original question before sending again."
    );
    Ok(())
}

fn finish_app(mut app: App, client: &mut sessions::Attachment) -> Result<()> {
    app.chat.widgets().retire_all();
    app.cancel_path_completion();
    app.chat.cancel_file_action();
    app.cancel_recovery();
    app.cancel_composer_paste(None);
    let endpoint = app.socket.clone();
    let socket = &endpoint;
    let result = Ok(());
    if socket.is_revoked() {
        let mut finished = Ok(());
        match app.jobs.finish() {
            Ok(completions) => {
                for completion in completions {
                    if completion.key.starts_with(composer_paste::JOB_PREFIX)
                        || completion.key == inline_widget::REPORT
                    {
                        continue;
                    }
                    if completion.key.starts_with("chat:") {
                        accumulate_cleanup(
                            &mut finished,
                            finish_chat_write(&mut app.chat, completion),
                        );
                        continue;
                    }
                    if completion.key.starts_with("roles:") {
                        accumulate_cleanup(&mut finished, roles_ui::finish(completion));
                        continue;
                    }
                    accumulate_cleanup(
                        &mut finished,
                        shutdown_result(completion.result.map(|_| ()), socket.session_ended()),
                    );
                }
            }
            Err(error) => accumulate_cleanup(&mut finished, Err(error)),
        }
        accumulate_cleanup(&mut finished, unresolved_chat_send(&app.chat));
        accumulate_cleanup(&mut finished, app.input.finish());
        accumulate_cleanup(
            &mut finished,
            shutdown_result(client.detach(), socket.session_ended()),
        );
        return finished;
    }
    app.retire_resize();
    let mut cleanup = Ok(());
    while app.consent.is_some() {
        let finished = app.finish_consent(ClipboardResponse::denied());
        let waiting = app
            .consent
            .as_ref()
            .is_some_and(|consent| consent.reply.is_some())
            && finished
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<updates::InputRejected>())
                .is_some_and(|rejected| !rejected.0.stopped && !rejected.0.unknown_outcome);
        if waiting && !app.responses.is_empty() {
            accumulate_cleanup(&mut cleanup, app.drain_responses());
            continue;
        }
        accumulate_cleanup(&mut cleanup, finished);
        break;
    }
    accumulate_cleanup(&mut cleanup, app.drain_responses());
    if let Err(error) = app.abort_listing("client detached before enhanced paste listing completed")
        && cleanup.is_ok()
    {
        cleanup = Err(error);
    }
    let panes = app.views.keys().cloned().collect::<Vec<_>>();
    for pane in panes {
        let retirement = app.retire_view(&pane, false);
        accumulate_cleanup(&mut cleanup, retirement);
    }
    let fallback = std::mem::take(&mut app.views);
    // A full local policy reserve means this intent was never dispatched.
    // Shutdown may synchronously admit it before draining blocked native input.
    for (pane, attached) in &fallback {
        if matches!(attached.retirement_policy, RetirementPolicy::Visible) {
            let mut spec = attached.spec.clone();
            spec.visible = false;
            spec.interactive = false;
            spec.clipboard = false;
            let revoke = socket
                .checked(Operation::Pane {
                    pane_id: pane.clone(),
                    request: PaneRequest::Update {
                        view_id: attached.view.clone(),
                        spec,
                    },
                })
                .map(|_| ());
            accumulate_cleanup(&mut cleanup, revoke);
        }
    }
    // No UI work remains. Finish accepted metadata/attach jobs without losing
    // late admitted view IDs, including results made stale by detach/navigation.
    match app.jobs.finish() {
        Ok(completions) => {
            for completion in completions {
                if completion.key.starts_with(composer_paste::JOB_PREFIX)
                    || completion.key == inline_widget::REPORT
                {
                    continue;
                }
                if completion.key.starts_with("chat:") {
                    accumulate_cleanup(&mut cleanup, finish_chat_write(&mut app.chat, completion));
                    continue;
                }
                if completion.key.starts_with("roles:") {
                    accumulate_cleanup(&mut cleanup, roles_ui::finish(completion));
                    continue;
                }
                match completion.result {
                    Ok(Background::Attached { pane, mut attached }) => {
                        accumulate_cleanup(
                            &mut cleanup,
                            detach_view(socket, &pane, &mut attached, false),
                        );
                    }
                    Ok(Background::CiRefresh {
                        owner,
                        target,
                        result,
                    }) => {
                        let known = !result.as_ref().is_err_and(transport::outcome_unknown);
                        app.popover.refresh_receipt(owner, &target, known);
                        accumulate_cleanup(&mut cleanup, result.context(completion.key));
                    }
                    Ok(
                        Background::Management(_)
                        | Background::Resize(_)
                        | Background::DisplayControl(_),
                    ) => {}
                    Ok(
                        Background::ComposerPaste(_)
                        | Background::ComposerPastePaths(_)
                        | Background::WidgetPrograms(_)
                        | Background::WidgetReport,
                    ) => {}
                    Ok(Background::Chat(_)) => accumulate_cleanup(
                        &mut cleanup,
                        Err(anyhow::anyhow!("chat receipt escaped its owner")),
                    ),
                    Ok(Background::Role(_)) => accumulate_cleanup(
                        &mut cleanup,
                        Err(anyhow::anyhow!("role receipt escaped its owner")),
                    ),
                    Ok(Background::Recovery(result)) => {
                        if let recovery_ui::Completion::Resumed {
                            result: Err(failure),
                            ..
                        } = *result
                            && failure.attempted
                        {
                            accumulate_cleanup(
                                &mut cleanup,
                                Err(failure.error.context("native conversation resume")),
                            );
                        }
                    }
                    Ok(Background::SessionStop(_)) => accumulate_cleanup(
                        &mut cleanup,
                        Err(anyhow::anyhow!(
                            "session stop receipt escaped its coordinator"
                        )),
                    ),
                    Err(error) => {
                        accumulate_cleanup(&mut cleanup, Err(error.context(completion.key)))
                    }
                }
            }
        }
        Err(error) => accumulate_cleanup(&mut cleanup, Err(error)),
    }
    accumulate_cleanup(&mut cleanup, unresolved_chat_send(&app.chat));
    for mut candidate in std::mem::take(&mut app.retiring_candidates) {
        // Never displayed, so no user input was addressed to this view.
        accumulate_cleanup(
            &mut cleanup,
            detach_view(socket, &candidate.pane, &mut candidate.attached, false),
        );
    }
    let retiring = std::mem::take(&mut app.retiring);
    let pointers = std::mem::take(app.pressed_pointers.get_mut());
    let drained = app.input.finish();
    for mut pointer in pointers {
        if !pointer.admitted {
            continue;
        }
        let operation = pointer
            .release
            .take()
            .unwrap_or_else(|| pointer.release_operation());
        accumulate_cleanup(&mut cleanup, socket.checked(operation).map(|_| ()));
    }
    // Only views whose final retirement was not admitted reach this fallback.
    // All accepted lane operations have settled before their explicit detach.
    for (pane, mut attached) in fallback {
        let focus_out = attached.retirement_focus_out;
        accumulate_cleanup(
            &mut cleanup,
            detach_view(socket, &pane, &mut attached, focus_out),
        );
    }
    let mut released = Ok(());
    for retired in retiring {
        let result = retired
            .receipt
            .recv()
            .context("pane input worker stopped before view retirement")
            .and_then(|result| result);
        drop(retired.attached);
        accumulate_cleanup(&mut released, result);
    }
    let lifecycle = client.lifecycle().map(|_| ());
    let detached = shutdown_result(client.detach(), socket.session_ended());
    shutdown_result(result, socket.session_ended())
        .and(cleanup)
        .and(drained)
        .and(released)
        .and(lifecycle)
        .and(detached)
}

fn shutdown_result(result: Result<()>, session_ended: bool) -> Result<()> {
    match result {
        Err(error) if transport::expected_shutdown(&error, session_ended) => Ok(()),
        result => result,
    }
}

fn accumulate_cleanup(result: &mut Result<()>, next: Result<()>) {
    if let Err(error) = next {
        if transport::expected_shutdown(&error, false) {
            return;
        }
        *result = match std::mem::replace(result, Ok(())) {
            Ok(()) => Err(error),
            Err(previous) => {
                Err(previous.context(format!("additional cleanup failure: {error:#}")))
            }
        };
    }
}
fn detach_view(
    socket: &Endpoint,
    pane: &str,
    attached: &mut Attached,
    focus_out: bool,
) -> Result<()> {
    let mut result = Ok(());
    if focus_out {
        accumulate_cleanup(
            &mut result,
            socket
                .checked(Operation::Pane {
                    pane_id: pane.into(),
                    request: PaneRequest::Focus {
                        view_id: attached.view.clone(),
                        focused: false,
                    },
                })
                .map(|_| ()),
        );
    }
    attached.pump.cancel();
    accumulate_cleanup(
        &mut result,
        socket
            .checked(Operation::Pane {
                pane_id: pane.into(),
                request: PaneRequest::Detach {
                    view_id: attached.view.clone(),
                },
            })
            .map(|_| ()),
    );
    result
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::tree;
    use std::{io, path::Path};

    #[test]
    fn physical_clipboard_drain_batches_actual_reads_and_yields_after_cancel_input() {
        use io::Seek;

        const FRAME_BYTES: usize = 4096;
        let mut frame =
            b"\x1b]5522;type=read:id=own:status=DATA:mime=YXBwbGljYXRpb24vb2N0ZXQtc3RyZWFt;"
                .to_vec();
        frame.resize(FRAME_BYTES - 2, b'A');
        frame.extend_from_slice(b"\x1b\\");
        let mut data = frame.repeat(INPUT_TURN_BYTES / FRAME_BYTES + 1);
        data.extend_from_slice(b"\x1b[27u");
        data.extend_from_slice(&frame.repeat(4));
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        file.rewind().unwrap();
        let mut demux = ReplyDemux::default();
        let mut parser = InputParser::new();
        let mut buffer = [0; INPUT_CHUNK_BYTES];
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut turn = PhysicalInputTurn::new(&mut buffer, deadline, true);
        let (mut reads, mut bytes_read, mut replies) = (0, 0, 0);
        while let Some(bytes) = turn.read(file.as_fd(), || alone(&file)).unwrap() {
            reads += 1;
            bytes_read += bytes.len();
            let parts = demux.feed(bytes);
            turn.limit_to_clipboard(&parts);
            for event in decode_input(&mut parser, parts, true) {
                assert!(matches!(
                    event,
                    ClientEvent::Reply(reply) if reply.as_slice() == &frame[2..FRAME_BYTES - 2]
                ));
                replies += 1;
            }
        }
        assert!(reads > 1, "the turn processed only one physical read");
        assert_eq!(bytes_read, INPUT_TURN_BYTES);
        assert_eq!(replies * FRAME_BYTES, bytes_read);

        let mut turn = PhysicalInputTurn::new(&mut buffer, deadline, true);
        let parts = demux.feed(turn.read(file.as_fd(), || alone(&file)).unwrap().unwrap());
        turn.limit_to_clipboard(&parts);
        let events = decode_input(&mut parser, parts, true);
        assert!(matches!(
            events.as_slice(),
            [ClientEvent::Reply(reply), ClientEvent::Reply(key)]
                if reply.as_slice() == &frame[2..FRAME_BYTES - 2] && key == b"key;27"
        ));
        assert!(turn.read(file.as_fd(), || alone(&file)).unwrap().is_none());
        let mut turn = PhysicalInputTurn::new(&mut buffer, deadline, true);
        let parts = demux.feed(turn.read(file.as_fd(), || alone(&file)).unwrap().unwrap());
        assert!(matches!(
            decode_input(&mut parser, parts, true).first(),
            Some(ClientEvent::Reply(reply)) if reply.as_slice() == &frame[2..FRAME_BYTES - 2]
        ));
    }

    fn alone(input: &impl AsFd) -> PollSet<'_> {
        PollSet::from_iter([PollFd::new(input, PollFlags::IN)])
    }

    #[test]
    fn physical_clipboard_drain_yields_to_expired_deadlines_and_new_wakes() {
        use io::Seek;

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![b'a'; INPUT_CHUNK_BYTES * 3]).unwrap();
        file.rewind().unwrap();
        let (wake, mut notify) = std::os::unix::net::UnixStream::pair().unwrap();
        // More quiet descriptors than the set holds without allocating, before the one that wakes.
        let quiet: Vec<_> = (0..40)
            .map(|_| std::os::unix::net::UnixStream::pair().unwrap())
            .collect();
        let watched = || {
            let mut fds = alone(&file);
            fds.extend(quiet.iter().map(|(fd, _)| PollFd::new(fd, PollFlags::IN)));
            fds.push(PollFd::new(&wake, PollFlags::IN));
            assert!(fds.spilled());
            fds
        };
        let mut buffer = [0; INPUT_CHUNK_BYTES];
        let mut expired = PhysicalInputTurn::new(&mut buffer, Instant::now(), true);
        assert!(
            !expired
                .read(file.as_fd(), watched)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(expired.read(file.as_fd(), watched).unwrap().is_none());

        let mut turn =
            PhysicalInputTurn::new(&mut buffer, Instant::now() + Duration::from_secs(30), true);
        assert!(
            !turn
                .read(file.as_fd(), watched)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        notify.write_all(b"1").unwrap();
        assert!(turn.read(file.as_fd(), watched).unwrap().is_none());
        assert_eq!(
            file.stream_position().unwrap(),
            (INPUT_CHUNK_BYTES * 2) as u64
        );
    }

    #[test]
    fn rich_material_clears_frame_labels_without_touching_application_cells() {
        let size = Size {
            cols: 18,
            rows: 8,
            cell_width: 9,
            cell_height: 18,
        };
        let mut frame = blank(size);
        let rect = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        text(&mut frame, 1, 0, "日本語 title", false);
        text(&mut frame, 1, 1, "native content", false);
        let application = frame.rows[1].clone();
        material_border(&mut frame, rect, false, &[]);
        assert_eq!(frame.rows[1].cells[1..17], application.cells[1..17]);
        assert!(
            frame.rows[0]
                .cells
                .iter()
                .all(|cell| cell.text == " " && cell.width == 1)
        );
        assert!(
            frame.rows[7]
                .cells
                .iter()
                .all(|cell| cell.text == " " && cell.width == 1)
        );
    }

    /// Display and focus `workspace`'s chat, creating whatever the fixture lacks.
    /// An existing layout keeps its panes and gains the chat beside them.
    pub(super) fn show_chat(app: &mut App, workspace: &str) {
        let pane_id = format!("{workspace}-chat");
        if !app.is_chat_pane(&pane_id) {
            let leaf = LayoutNode::Chat {
                pane_id: pane_id.clone(),
            };
            let current = app.state.window.clone();
            let window = match app
                .registry
                .workspaces
                .iter_mut()
                .find(|entry| entry.id == workspace)
            {
                Some(entry) => {
                    let index = entry
                        .windows
                        .iter()
                        .position(|window| Some(&window.id) == current.as_ref())
                        .unwrap_or(0);
                    &mut entry.windows[index]
                }
                None => {
                    app.registry.workspaces.push(Workspace {
                        id: workspace.into(),
                        name: workspace.into(),
                        revision: 1,
                        windows: vec![Window {
                            id: format!("{workspace}-window"),
                            name: "Chat".into(),
                            revision: 1,
                            layout: None,
                        }],
                    });
                    &mut app.registry.workspaces.last_mut().unwrap().windows[0]
                }
            };
            window.layout = Some(match window.layout.take() {
                Some(layout) => LayoutNode::Split {
                    axis: Axis::Horizontal,
                    ratio: 500,
                    first: Box::new(layout),
                    second: Box::new(leaf),
                },
                None => leaf,
            });
            app.registry.chat_panes.push(ChatPaneInfo {
                id: pane_id,
                workspace_id: workspace.into(),
                window_id: window.id.clone(),
            });
            app.registry.revision += 1;
        }
        app.open_chat(workspace.into(), None).unwrap();
        assert!(app.chat_active());
    }

    pub(super) fn fixture() -> (App, updates::Capture) {
        let registry = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 0,
            workspaces: Vec::new(),
            panes: Vec::new(),
        };
        let state = Controller::new(&registry);
        let (input, received) = InputPump::capture();
        static ENDPOINT: std::sync::LazyLock<Endpoint> =
            std::sync::LazyLock::new(|| Endpoint::unmanaged(Path::new("/unused-ui-test-endpoint")));
        let socket = ENDPOINT.clone();
        (
            App {
                socket,
                options: Options {
                    read_only: false,
                    detach_others: false,
                    clipboard_policy: "ask".into(),
                },
                session_action: None,
                namespace: (1, 1),
                tree: Arc::new(Mutex::new(Tree::default())),
                tree_press: None,
                sidebar_menu: None,
                sidebar_target: None,
                sidebar_backend_available: false,
                sidebar_has_workspace: false,
                backgrounded: false,
                notification_source: Some("session 0".into()),
                spawn_defaults: Some(SpawnDefaults {
                    argv: vec!["/bin/sh".into(), "-i".into()],
                    cwd: PathBuf::from("/fixture"),
                    home: PathBuf::from("/fixture/home"),
                    isolated_environment: true,
                    shell: Some("/bin/sh".into()),
                }),
                registry,
                state,
                chat: chat::Chat::default(),
                usage: crate::usage::State::default(),
                roles: roles_ui::State::default(),
                widgets_reported: false,
                views: HashMap::new(),
                display_runtime: None,
                graphical_views: HashMap::new(),
                display_input: None,
                physical_display_modifiers: 0,
                display_release_error: Default::default(),
                admitted_display: None,
                pane_feedback: HashMap::new(),
                retiring: Vec::new(),
                retiring_candidates: Vec::new(),
                jobs: jobs::Scope::new(8).unwrap(),
                management: HashMap::new(),
                path_completion: None,
                recent_directories: Vec::new(),
                selection_epoch: 0,
                presentation_epoch: 0,
                modal_epoch: 0,
                external_warning_presented: false,
                responses: Vec::new(),
                held: HashMap::new(),
                role_keys: Default::default(),
                key_events_report_releases: true,
                input,
                input_failures: HashMap::new(),
                view_failures: HashMap::new(),
                consent: None,
                answered: HashMap::new(),
                deferred: RefCell::new(VecDeque::new()),
                paste_offer: None,
                paste_target: None,
                composer_paste: None,
                enhanced_supported: None,
                colors: ColorProbe::default(),
                color_query_pending: false,
                last_button: MouseButton::None,
                pointer_capture: None,
                retired_overlay_button: None,
                sidebar_resize_hover: false,
                pressed_pointers: RefCell::new(Vec::new()),
                terminal_selection: selection::State::default(),
                identity_copy: identity_copy::State::default(),
                button_pointer: None,
                popover_button: None,
                resizing: resizing::State::default(),
                search: search::State::default(),
                finder: None,
                theme: crate::themes::ThemeId::default(),
                theme_picker: None,
                recovery: recovery_ui::State::default(),
                image_viewer: None,
                popover: crate::popover::Popover::new(size()),
                overlays: OverlayStack::default(),
                toasts: Arc::new(Mutex::new(toast::ToastStack::default())),
                diagnostics: Arc::new(Mutex::new(diagnostics::Store::default())),
                harness_hints: Arc::new(Mutex::new(harness_hint::Seen::default())),
                hint_cards: Vec::new(),
                session_diagnostic: None,
                diagnostic_view: None,
                guide: GuideCache::default(),
                chrome_graphics_enabled: true,
                fancy_chrome_available: false,
                pane_padding: 0,
                chat_collapsed: false,
                notified_focus: None,
                focus_out_pending: HashSet::new(),
                lease_pending: HashSet::new(),
                layout_activation_pending: None,
                focus_intent: None,
                host_focused: true,
            },
            received,
        )
    }

    fn metadata_session(app: &App, owner: TreeOwner, status: SessionStatus) -> Arc<tree::Session> {
        let mut sidebar = Sidebar::default();
        sidebar.reconcile(
            &app.registry,
            app.state.workspace.as_deref(),
            app.state.window.as_deref(),
            app.state.focused.as_deref(),
        );
        Arc::new(tree::Session {
            owner,
            can_stop: status == SessionStatus::Online,
            project_host: Default::default(),
            group: SessionGroup {
                name: format!("session {}", owner.slot),
                host: None,
                status,
                detail: String::new(),
            },
            registry: Arc::new(app.registry.clone()),
            rows: sidebar.rows.clone().into(),
            workspace: app.state.workspace.clone(),
            window: app.state.window.clone(),
            focused: app.state.focused.clone(),
            snapshots: Arc::new(HashMap::new()),
            statuses: Arc::new(HashMap::new()),
            history: Arc::new(HashMap::new()),
        })
    }
    pub(super) fn publish_test_tree(app: &mut App) {
        let owner = app.tree_owner();
        let metadata = metadata_session(app, owner, SessionStatus::Online);
        app.tree.lock().unwrap().reconcile(vec![metadata], owner);
        app.synchronize_tree_focus();
    }

    #[test]
    fn unavailable_session_has_no_native_launch_authority_or_native_hints() {
        use crate::keyguide::Action;
        let (mut app, _) = fixture();
        app.socket = Endpoint::unavailable();
        app.spawn_defaults = None;
        for action in [
            Action::CreateWorkspace,
            Action::CreateTerminal,
            Action::OpenFinder,
            Action::StartSearch,
            Action::StartResize,
            Action::SplitHorizontal,
            Action::SendPrefix,
        ] {
            assert!(!app.supports_action(action));
        }
        for action in [
            Action::EnterSessions,
            Action::ReconnectSession,
            Action::OpenThemes,
            Action::Detach,
        ] {
            assert!(app.supports_action(action));
        }
        let error = app
            .open_form(FormKind::CreateWorkspace, "new".into())
            .unwrap_err();
        assert!(transport::detached_before_dispatch(&error));
        assert!(app.state.form.is_none());
        assert!(app.spawn_defaults.is_none());
    }

    #[test]
    fn clipboard_callbacks_accept_only_the_original_attachment_generation() {
        let (mut app, _) = fixture();
        app.namespace = (1, 2);
        app.consent = Some(consent(false));
        for id in ["a2g2_request", "a1g1_request"] {
            app.device_reply(
                format!("5522;type=read:id={id}:status=DATA:mime=dGV4dC9wbGFpbg==;b2xk").as_bytes(),
            )
            .unwrap();
            assert!(app.consent.as_ref().unwrap().state.contents.is_empty());
        }
        app.device_reply(
            b"5522;type=read:id=a1g2_request:status=DATA:mime=dGV4dC9wbGFpbg==;bmF0aXZl",
        )
        .unwrap();
        let consent = app.consent.as_ref().unwrap();
        assert_eq!(
            consent.state.id, "request",
            "native callback identity must not be rewritten"
        );
        assert_eq!(consent.state.contents[0].data, b"native");
        assert!(
            app.session_navigation_allowed(),
            "an already-dispatched device callback cannot stall another session"
        );
        app.consent.as_mut().unwrap().state.sent = false;
        assert!(
            !app.session_navigation_allowed(),
            "user-decision modal retains capture"
        );
    }

    #[test]
    fn legacy_keys_do_not_wait_for_releases_the_host_cannot_report() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        physical_keys(&mut app, b"a").unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Key { .. },
                ..
            }
        ));
        assert!(app.held.is_empty());
        app.backgrounded = true;
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Update { .. },
                ..
            }
        ));
        app.retire_view("focused-pane", true).unwrap();
        assert!(!app.views.contains_key("focused-pane"));
    }

    #[test]
    fn hidden_view_retirement_keeps_owed_key_release_on_its_original_view() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.backgrounded = true;
        app.key(key("KeyA"), &mut io::sink(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.action == KeyAction::Press));
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Update { spec, .. },
        } if pane_id == "focused-pane" && !spec.visible && !spec.interactive && !spec.clipboard));
        app.retire_view("focused-pane", true).unwrap();
        assert!(app.views.contains_key("focused-pane"));
        assert!(
            app.views
                .get_mut("focused-pane")
                .unwrap()
                .pump
                .latest()
                .unwrap()
                .is_none()
        );
        let mut release = key("KeyA");
        release.action = KeyAction::Release;
        app.key(release, &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event },
        } if pane_id == "focused-pane" && view_id == "focused-view" && event.action == KeyAction::Release));
        assert!(app.held.is_empty());
        app.retire_view("focused-pane", true).unwrap();
        assert!(!app.views.contains_key("focused-pane"));
    }

    #[test]
    fn host_focus_loss_settles_all_keys_on_original_views_and_consumes_late_releases() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        for name in ["ShiftLeft", "KeyA"] {
            app.key(key(name), &mut io::sink(), size(), &[]).unwrap();
            capture.try_recv().unwrap();
        }
        attach_named_fixture(&mut app, "peer", "peer-view");
        app.key(key("KeyB"), &mut io::sink(), size(), &[]).unwrap();
        capture.try_recv().unwrap();
        app.backgrounded = true;
        app.retire_view("focused-pane", true).unwrap();
        capture.try_recv().unwrap();
        app.retire_view("focused-pane", true).unwrap();
        assert!(app.views.contains_key("focused-pane"));

        app.host_focus_changed(false).unwrap();
        let mut released = HashSet::new();
        while let Ok(operation) = capture.try_recv() {
            if let Operation::Pane {
                pane_id,
                request: PaneRequest::Key { view_id, event },
            } = operation
            {
                assert_eq!(event.action, KeyAction::Release);
                released.insert((pane_id, view_id, event.key));
            }
        }
        assert_eq!(
            released,
            HashSet::from([
                (
                    "focused-pane".into(),
                    "focused-view".into(),
                    "ShiftLeft".into()
                ),
                ("focused-pane".into(), "focused-view".into(), "KeyA".into()),
                ("peer".into(), "peer-view".into(), "KeyB".into()),
            ])
        );
        assert!(app.held.is_empty());
        app.retire_view("focused-pane", true).unwrap();
        assert!(!app.views.contains_key("focused-pane"));
        while capture.try_recv().is_ok() {}
        app.host_focus_changed(true).unwrap();
        while capture.try_recv().is_ok() {}
        for name in ["ShiftLeft", "KeyA", "KeyB"] {
            let mut release = key(name);
            release.action = KeyAction::Release;
            app.key(release, &mut io::sink(), size(), &[]).unwrap();
        }
        assert!(
            capture.try_recv().is_err(),
            "late key-up reached another view"
        );
        app.key(key("KeyA"), &mut io::sink(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "peer" && event.action == KeyAction::Press));
    }

    #[test]
    fn key_release_keeps_its_owner_when_admission_is_full_and_retires_after_retry() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.key(key("KeyA"), &mut io::sink(), size(), &[]).unwrap();
        capture.try_recv().unwrap();
        let mut occupied = std::iter::from_fn(|| {
            app.input
                .reserve(Operation::Pane {
                    pane_id: "busy".into(),
                    request: PaneRequest::Key {
                        view_id: "busy-view".into(),
                        event: key("KeyB"),
                    },
                })
                .ok()
        })
        .collect::<Vec<_>>();
        app.host_focus_changed(false).unwrap();
        assert!(app.held["KeyA"].pending);
        assert!(app.flush_key_releases().is_err());
        assert!(capture.try_recv().is_err());
        app.retire_view("focused-pane", true).unwrap();
        capture.try_recv().unwrap();
        app.retire_view("focused-pane", true).unwrap();
        assert!(app.views.contains_key("focused-pane"));
        let mut physical_release = key("KeyA");
        physical_release.action = KeyAction::Release;
        physical_release.modifiers = 4;
        assert!(
            app.key(physical_release, &mut io::sink(), size(), &[])
                .is_err()
        );
        assert!(app.key(key("KeyA"), &mut io::sink(), size(), &[]).is_err());
        assert!(app.held["KeyA"].pending);
        occupied.pop();
        app.flush_key_releases().unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event },
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == KeyAction::Release && event.modifiers == 4));
        assert!(app.held.is_empty());
        app.flush_key_releases().unwrap();
        assert!(capture.try_recv().is_err());
        drop(occupied);
        app.retire_view("focused-pane", true).unwrap();
        assert!(!app.views.contains_key("focused-pane"));
    }

    #[test]
    fn focus_loss_key_release_follows_accepted_paste_and_suffix_without_cancelling_them() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.key(key("KeyA"), &mut io::sink(), size(), &[]).unwrap();
        capture.try_recv().unwrap();
        let mut paste = consent(true);
        paste.pane = "focused-pane".into();
        paste.view = "focused-view".into();
        app.consent = Some(paste);
        app.enqueue(
            "focused-pane",
            PaneRequest::Key {
                view_id: "focused-view".into(),
                event: key("Enter"),
            },
        )
        .unwrap();
        app.host_focus_changed(false).unwrap();
        assert!(app.held["KeyA"].pending);
        assert!(capture.try_recv().is_err());
        app.finish_consent(ClipboardResponse {
            result: ClipboardResult::Success,
            contents: vec![ClipboardContent {
                mime: "text/plain".into(),
                data: b"accepted-paste".to_vec(),
            }],
            available: Vec::new(),
            remember: false,
        })
        .unwrap();
        app.flush_key_releases().unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::PasteContents { contents, .. },
        } if pane_id == "focused-pane" && contents[0].data == b"accepted-paste"));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.key == "Enter" && event.action == KeyAction::Press));
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Focus { focused: false, .. },
                ..
            }
        ));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.key == "KeyA" && event.action == KeyAction::Release));
        assert!(app.held.is_empty());
    }

    #[test]
    fn tree_click_selects_on_release_and_consumes_the_whole_gesture() {
        let (mut app, capture) = fixture();
        let own = app.tree_owner();
        let foreign = TreeOwner {
            slot: 1,
            generation: 7,
        };
        app.tree.lock().unwrap().reconcile(
            vec![
                metadata_session(&app, own, SessionStatus::Online),
                metadata_session(&app, foreign, SessionStatus::Online),
            ],
            own,
        );
        let target = TreeTarget {
            owner: foreign,
            node: TreeNode::Session,
        };
        let row = {
            let tree = app.tree.lock().unwrap();
            let index = tree
                .rows
                .iter()
                .position(|row| row.target.as_ref() == Some(&target))
                .unwrap();
            (index - tree.scroll) as u16 + 2
        };
        let tree_hits = vec![(target.clone(), row)];
        let size = size();
        let frame = blank(size);
        let hits = Scene {
            size,
            surfaces: vec![Surface {
                id: "ui:chrome",
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                },
                frame: &frame,
                palette: None,
                content: SurfaceContent::Cells,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
            }],
        }
        .hit_map();
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        for (suffix, pressed) in [('M', true), ('m', false)] {
            let packet = format!("\x1b[<0;3;{}{suffix}", row + 1);
            for event in decode_input(&mut parser, demux.feed(packet.as_bytes()), false) {
                let ClientEvent::Mouse {
                    event,
                    button,
                    action,
                } = event
                else {
                    panic!("expected mouse event");
                };
                app.mouse(event, Some((button, action)), size, &[], &tree_hits, &hits)
                    .unwrap();
            }
            if pressed {
                assert!(app.session_action.is_none());
                assert!(matches!(app.pointer_capture, Some(PointerCapture::Ui)));
            }
        }
        assert!(matches!(app.session_action, Some(SessionAction::Tree {
            target: ref selected, action: crate::keyguide::Action::ActivateSelected, ..
        }) if selected == &target));
        assert_eq!(app.tree.lock().unwrap().cursor.as_ref(), Some(&target));
        assert!(
            app.state.sidebar.cursor.is_none(),
            "foreign IDs must not enter local context"
        );
        assert!(app.pointer_capture.is_none());
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn foreign_tree_navigation_uses_source_capabilities_without_local_native_ids() {
        use crate::keyguide::Action;
        let (mut app, capture) = fixture();
        unavailable_fixture(&mut app);
        let own = app.tree_owner();
        let foreign = TreeOwner {
            slot: 9,
            generation: 3,
        };
        let native = SidebarTarget::Pane {
            workspace: "history".into(),
            pane: "focused-pane".into(),
        };
        let selected = TreeTarget {
            owner: foreign,
            node: TreeNode::Native(native.clone()),
        };
        let source = metadata_session(&app, own, SessionStatus::Online);
        let foreign_source = metadata_session(&app, foreign, SessionStatus::Online);
        {
            let mut tree = app.tree.lock().unwrap();
            tree.reconcile(vec![source.clone(), foreign_source], own);
            tree.enter();
            tree.select(selected.clone());
            tree.hover(Some(&selected));
        }
        app.synchronize_tree_focus();
        assert!(app.state.sidebar.active);
        assert_eq!(app.state.sidebar.cursor, None);
        assert_eq!(app.state.sidebar.hover, None);
        assert!(app.supports_action(Action::CreateTerminal));
        let current_workspace = app.state.workspace.clone();
        app.key(key("ArrowUp"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert_eq!(app.state.workspace, current_workspace);
        assert_eq!(
            app.tree.lock().unwrap().cursor.as_ref().unwrap().owner,
            foreign
        );
        assert!(app.session_action.is_none());
        app.tree.lock().unwrap().reconcile(
            vec![
                source,
                metadata_session(&app, foreign, SessionStatus::Offline),
            ],
            own,
        );
        app.synchronize_tree_focus();
        assert_eq!(app.guide_context(), crate::keyguide::Context::Sessions);
        assert!(!app.supports_action(Action::CreateWorkspace));
        assert!(!app.supports_action(Action::CreateTerminal));
        let mut reconnect = key("KeyR");
        reconnect.text = "R".into();
        reconnect.modifiers = 1;
        app.key(reconnect, &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(app.session_action, Some(SessionAction::Tree {
            target: TreeTarget { owner, node: TreeNode::Session },
            action: Action::ReconnectSession, ..
        }) if owner == foreign));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn headless_online_tree_keeps_sidebar_creation_on_its_exact_owner() {
        let (mut app, capture) = fixture();
        publish_test_tree(&mut app);
        app.enter_sessions();
        assert!(app.state.sidebar.active);
        let mut create = key("KeyN");
        create.text = "n".into();
        app.key(create, &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(app.session_action, Some(SessionAction::Tree {
            target: TreeTarget { owner, node: TreeNode::Session },
            action: crate::keyguide::Action::CreateWorkspace, ..
        }) if owner == app.tree_owner()));
        assert!(
            app.state.form.is_none(),
            "coordinator must dispatch the owning context"
        );
        assert!(capture.try_recv().is_err());
    }

    fn theme_key(app: &mut App, key: &str, text: &str, modifiers: u16) {
        for action in [KeyAction::Press, KeyAction::Release] {
            app.key(
                KeyEvent {
                    key: key.into(),
                    text: text.into(),
                    modifiers,
                    action,
                    unshifted_codepoint: 0,
                },
                &mut Vec::new(),
                size(),
                &[],
            )
            .unwrap();
        }
    }

    #[test]
    fn theme_preview_cancel_restores_the_last_commit_and_empty_results_cannot_commit() {
        use crate::themes::ThemeId;
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        let metadata = &mut app.views.get_mut("focused-pane").unwrap().metadata;
        metadata.size_owner = Some(bkpr_protocol::SizeOwner {
            view_id: "focused-view".into(),
            size: size(),
        });
        metadata.color_overrides = Some(Default::default());
        let pending = || {
            std::iter::from_fn(|| received.try_recv().ok())
                .filter_map(|op| match op {
                    Operation::Pane {
                        request: request @ PaneRequest::Colors { .. },
                        ..
                    } => Some(request),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        app.colors.truecolor = true;
        app.colors.foreground = Some([220, 230, 240]);
        app.colors.background = Some([20, 30, 40]);
        app.colors
            .palette
            .extend((0..256).map(|index| (index, [3, 4, 5])));
        app.sync_pane_colors().unwrap();
        assert!(matches!(
            pending().as_slice(),
            [PaneRequest::Colors {
                palette: Some(_),
                ansi: None,
                ..
            }]
        ));
        theme_key(&mut app, "KeyB", "", 2);
        theme_key(&mut app, "KeyT", "t", 0);
        app.paste("Solarized Light".into()).unwrap();
        assert_eq!(app.theme, ThemeId::SolarizedLight);
        app.sync_pane_colors().unwrap();
        assert!(pending().is_empty());
        theme_key(&mut app, "Enter", "", 0);
        assert!(app.theme_picker.is_none());
        app.sync_pane_colors().unwrap();
        assert!(matches!(pending().as_slice(),
            [PaneRequest::Colors { foreground: Some([101, 123, 131]), background: Some([253, 246, 227]), palette: None, ansi: Some(ansi), .. }]
                if ansi[1] == [220, 50, 47]));
        theme_key(&mut app, "KeyB", "", 2);
        theme_key(&mut app, "KeyT", "t", 0);
        assert_eq!(
            app.theme_picker.as_ref().unwrap().list.selected(),
            Some(&ThemeId::SolarizedLight)
        );
        app.paste("not-a-theme".into()).unwrap();
        theme_key(&mut app, "Enter", "", 0);
        assert!(app.theme_picker.is_some());
        assert_eq!(app.theme, ThemeId::SolarizedLight);
        theme_key(&mut app, "KeyU", "", 2);
        app.paste("Tokyo Night Day".into()).unwrap();
        assert_eq!(app.theme, ThemeId::TokyoNightDay);
        app.sync_pane_colors().unwrap();
        assert!(pending().is_empty());
        theme_key(&mut app, "Escape", "", 0);
        assert!(app.theme_picker.is_none());
        assert_eq!(app.theme, ThemeId::SolarizedLight);
        app.sync_pane_colors().unwrap();
        assert!(pending().is_empty());

        app.views
            .get_mut("focused-pane")
            .unwrap()
            .metadata
            .lease_generation += 2;
        app.sync_pane_colors().unwrap();
        assert!(matches!(
            pending().as_slice(),
            [PaneRequest::Colors {
                palette: Some(_),
                ansi: Some(_),
                ..
            }]
        ));

        app.colors.foreground = None;
        app.colors.background = None;
        app.begin_theme_picker();
        app.paste("Terminal (inferred)".into()).unwrap();
        theme_key(&mut app, "Enter", "", 0);
        assert!(matches!(
            pending().as_slice(),
            [PaneRequest::Colors {
                foreground: None,
                background: None,
                ansi: None,
                ..
            }]
        ));
        let (fresh, _) = fixture();
        assert_eq!(fresh.theme, ThemeId::Terminal);
    }

    #[test]
    fn terminal_notifications_refresh_behind_preview_and_cancel_uses_latest_colors() {
        use crate::themes::{Palette, ThemeId};
        let (mut app, _) = fixture();
        app.colors.truecolor = true;
        app.colors.foreground = Some([220, 230, 240]);
        app.colors.background = Some([20, 30, 40]);
        app.begin_theme_picker();
        app.paste("Catppuccin Mocha".into()).unwrap();
        assert_eq!(app.theme, ThemeId::CatppuccinMocha);
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        for event in decode_input(&mut parser, demux.feed(b"\x1b[?997;2n"), false) {
            let ClientEvent::Reply(reply) = event else {
                panic!("theme report became input")
            };
            app.color_reply(&reply);
        }
        assert!(app.color_query_pending);
        app.color_reply(b"10;rgb:1111/2222/3333");
        app.color_reply(b"11;rgb:eeee/dddd/cccc");
        let mut palette = Palette::default();
        palette.update(&app.colors, app.theme);
        assert_eq!(palette.probe().background, Some([0x1e, 0x1e, 0x2e]));
        assert_eq!(app.theme, ThemeId::CatppuccinMocha);
        app.cancel_modal();
        palette.update(&app.colors, app.theme);
        assert_eq!(app.theme, ThemeId::Terminal);
        assert_eq!(palette.probe().foreground, Some([0x11, 0x22, 0x33]));
        assert_eq!(palette.probe().background, Some([0xee, 0xdd, 0xcc]));
    }

    #[test]
    fn passive_guide_tracks_ownership_and_sidebar_fit_without_application_input() {
        let (mut app, received) = fixture();
        let size = Size {
            cols: 120,
            rows: 36,
            cell_width: 9,
            cell_height: 18,
        };
        app.state.sidebar.active = false;
        app.fancy_chrome_available = true;
        app.refresh_guide(size);
        let sidebar = app.screen_geometry(size).0;
        let normal = app.guide_geometry(size).unwrap();
        assert_eq!(normal.x, sidebar.x);
        assert_eq!(normal.y + normal.height, size.rows);
        assert_eq!(app.guide_accent(), None);
        let usage = app.usage_layout(size).unwrap().outer();
        assert_eq!(usage.width, sidebar.width + 1);
        assert_eq!(usage.width, normal.width);
        assert_eq!(usage.y + usage.height, normal.y);
        assert_eq!(app.guide_rows(size), size.rows - usage.y);
        let layout = app.usage_layout(size).unwrap().popup();
        app.overlays.present(
            crate::usage::SURFACE_ID,
            layout.placement(),
            OverlayPolicy::COMPANION,
            None,
        );
        assert!(!app.resize_overlay_blocked(size, sidebar.width - 1, usage.y + 1));
        assert!(app.resize_overlay_blocked(size, layout.body().x, layout.body().y));
        app.overlays.remove(crate::usage::SURFACE_ID);
        let tree_rows = crate::controller::sidebar_content_rows(sidebar, app.guide_rows(size));
        assert!(2 + tree_rows as u16 <= usage.y);
        app.options.read_only = true;
        assert_eq!(app.guide_accent(), None);
        app.state.prefix = true;
        app.refresh_guide(size);
        assert_eq!(app.guide_accent(), Some(3));
        assert!(app.guide_geometry(size).is_some());
        app.state.prefix = false;
        app.state.sidebar.active = true;
        app.refresh_guide(size);
        assert_eq!(app.guide_accent(), Some(4));
        assert_eq!(app.guide_geometry(size).unwrap().x, sidebar.x);
        app.state.sidebar.active = false;
        let narrow = Size {
            cols: 30,
            rows: 18,
            ..size
        };
        let sidebar = app.screen_geometry(narrow).0;
        app.fancy_chrome_available = true;
        app.refresh_guide(narrow);
        assert!(app.guide_geometry(narrow).unwrap().width > sidebar.width);
        assert_eq!(app.usage_area(narrow).width, sidebar.width + 1);
        app.chrome_graphics_enabled = false;
        app.refresh_guide(narrow);
        let guide = app.guide_geometry(narrow).unwrap();
        assert_eq!(guide.x, sidebar.x);
        assert!(guide.x + guide.width <= sidebar.x + sidebar.width);
        assert_eq!(app.usage_area(narrow).width, sidebar.width);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn sidebar_usage_keys_do_not_reach_the_application_and_escape_returns_to_tree() {
        let (mut app, received) = fixture();
        let size = Size {
            cols: 120,
            rows: 40,
            cell_width: 10,
            cell_height: 20,
        };
        app.enter_sidebar();
        app.refresh_guide(size);
        let mut event = key("KeyU");
        event.text = "u".into();
        assert!(app.sidebar_key(&event, size).unwrap());
        assert_eq!(app.guide_context(), crate::keyguide::Context::Usage);
        assert!(app.sidebar_key(&key("End"), size).unwrap());
        assert!(app.sidebar_key(&key("Escape"), size).unwrap());
        assert!(app.state.sidebar.active);
        assert!(!app.usage.focused);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn usage_shortcut_tracks_fitted_capacity_without_a_guide_feedback_loop() {
        use crate::keyguide::Action;
        let (mut app, received) = fixture();
        app.enter_sidebar();
        app.fancy_chrome_available = true;
        for fancy in [false, true] {
            app.chrome_graphics_enabled = fancy;
            for rows in 1..=40 {
                let size = Size {
                    cols: 120,
                    rows,
                    cell_width: 10,
                    cell_height: 20,
                };
                app.refresh_guide(size);
                let available = app.usage_layout(size).is_some();
                assert_eq!(
                    app.supports_action(Action::FocusUsage),
                    available,
                    "height {rows}, fancy {fancy}"
                );
                let revision = app.guide.revision;
                app.refresh_guide(size);
                assert_eq!(app.guide.revision, revision);
                let mut event = key("KeyU");
                event.text = "u".into();
                assert!(app.sidebar_key(&event, size).unwrap());
                assert_eq!(app.usage.focused, available);
                app.usage.focused = false;
            }
        }
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn unavailable_usage_shortcut_preserves_an_existing_metadata_popup() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        app.enter_sidebar();
        show_ci_popover(&mut app);
        let popup = app.popover.body_rect().unwrap();
        let hover = app.tree.lock().unwrap().hover.clone();
        for fancy in [false, true] {
            app.chrome_graphics_enabled = fancy;
            app.fancy_chrome_available = true;
            let size = Size {
                cols: 120,
                rows: 8,
                cell_width: 10,
                cell_height: 20,
            };
            app.refresh_guide(size);
            let mut event = key("KeyU");
            event.text = "u".into();
            assert!(app.sidebar_key(&event, size).unwrap());
            assert!(!app.usage.focused);
            assert_eq!(app.popover.body_rect(), Some(popup));
            assert_eq!(app.tree.lock().unwrap().hover, hover);
        }
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn sidebar_menu_fill_contrasts_with_both_sides_when_crossing_the_divider() {
        use window::PopupRim;
        let (mut app, _) = fixture();
        app.chrome_graphics_enabled = false;
        let sidebar = ColorSource::Rgb([5; 3]);
        let pane = ColorSource::Rgb([180; 3]);
        let outer = Rect {
            x: 10,
            y: 3,
            width: 10,
            height: 6,
        };
        let divider = 20;
        let crossed = Rect { x: 15, ..outer };
        let in_pane = Rect { x: 20, ..outer };
        assert_eq!(
            app.sidebar_menu_rim(outer, divider, pane, sidebar, pane),
            PopupRim::Fill
        );
        assert_eq!(
            app.sidebar_menu_rim(in_pane, divider, sidebar, sidebar, pane),
            PopupRim::Fill
        );
        assert_eq!(
            app.sidebar_menu_rim(crossed, divider, pane, sidebar, pane),
            PopupRim::Outline
        );
        assert_eq!(
            app.sidebar_menu_rim(crossed, divider, sidebar, sidebar, pane),
            PopupRim::Outline
        );
        assert_eq!(
            app.sidebar_menu_rim(crossed, divider, sidebar, pane, ColorSource::Default),
            PopupRim::Outline
        );
    }

    #[test]
    fn picker_guide_stays_visible_and_drops_submit_when_search_has_no_result() {
        let (mut app, received) = fixture();
        let size = Size {
            cols: 120,
            rows: 44,
            cell_width: 9,
            cell_height: 18,
        };
        app.begin_theme_picker();
        app.refresh_guide(size);
        let rect = app.guide_geometry(size).unwrap();
        assert_eq!(rect.y + rect.height, size.rows);
        assert_eq!(rect.x, app.screen_geometry(size).0.x);
        assert!(
            app.guide
                .content
                .expanded
                .iter()
                .any(|row| row.contains("Enter"))
        );
        let mut text = key("KeyZ");
        text.text = "this-theme-does-not-exist".into();
        app.key(text, &mut Vec::new(), size, &[]).unwrap();
        app.refresh_guide(size);
        assert!(
            !app.guide
                .content
                .expanded
                .iter()
                .any(|row| row.contains("Enter"))
        );
        assert!(app.guide_geometry(size).is_some());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn private_theme_notifications_decode_and_coalesce_one_refresh_per_batch() {
        let wire = b"\x1b[?997;1n\x1b[?997;2n";
        let (mut app, _) = fixture();
        for split in 0..=wire.len() {
            app.colors.truecolor = true;
            app.colors.foreground = Some([220, 230, 240]);
            app.colors.background = Some([20, 30, 40]);
            app.colors.palette.insert(2, [80, 180, 100]);
            let mut parser = InputParser::new();
            let mut demux = ReplyDemux::default();
            let mut events = decode_input(&mut parser, demux.feed(&wire[..split]), false);
            events.extend(decode_input(&mut parser, demux.feed(&wire[split..]), false));
            assert_eq!(events.len(), 2, "split {split}");
            for event in events {
                let ClientEvent::Reply(response) = event else {
                    panic!(
                        "private theme notification leaked to application input at split {split}"
                    );
                };
                app.color_reply(&response);
            }
            assert!(app.colors.truecolor);
            assert!(app.colors.foreground.is_none());
            assert!(app.colors.background.is_none());
            assert!(app.colors.palette.is_empty());
            assert!(app.color_query_pending);
            let mut out = Vec::new();
            app.flush_color_query(&mut out).unwrap();
            assert_eq!(out, ColorProbe::query(), "split {split}");
            assert!(!app.color_query_pending);
            app.flush_color_query(&mut out).unwrap();
            assert_eq!(out, ColorProbe::query(), "duplicate flush at split {split}");
        }

        app.colors.foreground = Some([220, 230, 240]);
        app.colors.background = Some([20, 30, 40]);
        app.colors.palette.insert(2, [80, 180, 100]);
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        let mut typed = String::new();
        for event in decode_input(&mut parser, demux.feed(b"before\x1b[?997;3nafter"), false) {
            let ClientEvent::Legacy(InputEvent::Key(key)) = event else {
                panic!("unknown theme mode must not become a reply or consume adjacent typing");
            };
            typed.push_str(&key_event(key).text);
        }
        assert_eq!(typed, "beforeafter");
        let events = decode_input(
            &mut parser,
            demux.feed(b"\x1b[200~literal\x1b[?997;1ntext\x1b[201~"),
            false,
        );
        let [ClientEvent::Legacy(InputEvent::Paste(text))] = events.as_slice() else {
            panic!("a pasted notification must remain one literal paste");
        };
        assert_eq!(text, "literal\x1b[?997;1ntext");
        assert_eq!(app.colors.foreground, Some([220, 230, 240]));
        assert_eq!(app.colors.background, Some([20, 30, 40]));
        assert_eq!(app.colors.palette.get(&2), Some(&[80, 180, 100]));
        let mut out = Vec::new();
        app.flush_color_query(&mut out).unwrap();
        assert!(out.is_empty());
    }
    fn consent(paste: bool) -> DeviceConsent {
        DeviceConsent {
            choices: ChoiceRow::default(),
            pane: "origin-pane".into(),
            view: "origin-view".into(),
            reply: None,
            reservation: None,
            state: Consent {
                id: "request".into(),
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
                started: Instant::now(),
                sent: true,
                allowed: true,
                contents: Vec::new(),
                available: Vec::new(),
                enhanced_supported: Some(true),
                paste,
                password: None,
            },
        }
    }
    pub(super) fn key(name: &str) -> KeyEvent {
        KeyEvent {
            key: name.into(),
            text: String::new(),
            modifiers: 0,
            action: KeyAction::Press,
            unshifted_codepoint: 0,
        }
    }
    pub(super) fn size() -> Size {
        Size {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        }
    }
    #[test]
    fn slow_paste_blocks_only_origin_and_preserves_fifo_after_focus_changes() {
        let (mut app, received) = fixture();
        app.consent = Some(consent(true));
        app.state.focused = Some("other-pane".into());
        app.enqueue(
            "origin-pane",
            PaneRequest::Key {
                view_id: "origin-view".into(),
                event: key("Enter"),
            },
        )
        .unwrap();
        assert!(received.try_recv().is_err());
        app.enqueue(
            "other-pane",
            PaneRequest::Key {
                view_id: "other-view".into(),
                event: key("KeyA"),
            },
        )
        .unwrap();
        assert!(
            matches!(received.try_recv().unwrap(),Operation::Pane{pane_id,request:PaneRequest::Key{..}}if pane_id=="other-pane")
        );
        app.finish_consent(ClipboardResponse {
            result: ClipboardResult::Success,
            contents: vec![ClipboardContent {
                mime: "text/plain".into(),
                data: b"paste-sentinel".to_vec(),
            }],
            available: Vec::new(),
            remember: false,
        })
        .unwrap();
        assert!(
            matches!(received.try_recv().unwrap(),Operation::Pane{pane_id,request:PaneRequest::PasteContents{view_id,contents,..}}if pane_id=="origin-pane"&&view_id=="origin-view"&&contents[0].data==b"paste-sentinel")
        );
        assert!(
            matches!(received.try_recv().unwrap(),Operation::Pane{pane_id,request:PaneRequest::Key{view_id,event}}if pane_id=="origin-pane"&&view_id=="origin-view"&&event.key=="Enter")
        );
    }
    #[test]
    fn failed_paste_never_releases_following_input() {
        let (mut app, received) = fixture();
        app.consent = Some(consent(true));
        app.enqueue(
            "origin-pane",
            PaneRequest::Key {
                view_id: "origin-view".into(),
                event: key("Enter"),
            },
        )
        .unwrap();
        assert!(app.finish_consent(ClipboardResponse::denied()).is_err());
        assert!(received.try_recv().is_err());
    }
    #[test]
    fn clipboard_answer_stays_bound_to_origin_after_focus_changes() {
        let (mut app, received) = fixture();
        app.consent = Some(consent(false));
        app.state.focused = Some("other-pane".into());
        app.finish_consent(ClipboardResponse::denied()).unwrap();
        assert!(
            matches!(received.try_recv().unwrap(),Operation::Pane{pane_id,request:PaneRequest::Clipboard{view_id,request_id,..}}if pane_id=="origin-pane"&&view_id=="origin-view"&&request_id=="request")
        );
    }
    #[test]
    fn pending_capability_consumes_consent_key_release_and_repeat() {
        let (mut app, received) = fixture();
        let mut request = consent(false);
        request.state.sent = false;
        request.state.allowed = false;
        request.state.enhanced_supported = None;
        app.consent = Some(request);
        let mut press = key("KeyY");
        press.text = "y".into();
        let mut out = Vec::new();
        app.key(press.clone(), &mut out, size(), &[]).unwrap();
        assert!(app.consent.as_ref().unwrap().state.allowed);
        assert!(!app.consent.as_ref().unwrap().state.sent);
        app.consent = None;
        for action in [KeyAction::Repeat, KeyAction::Release] {
            let mut event = press.clone();
            event.action = action;
            app.key(event, &mut out, size(), &[]).unwrap();
        }
        assert!(received.try_recv().is_err());
        assert!(!app.state.suppressed.contains("KeyY"));
    }
    fn unavailable_fixture(app: &mut App) {
        attach_fixture(app);
        app.views.clear();
        app.notified_focus = None;
        app.registry.panes[0].status = PaneStatus::Stopped;
        app.registry.panes[0].workspace_id = Some("history".into());
        app.registry.panes[0].window_id = Some("history-window".into());
        app.registry.panes[0].cwd = "/recorded/cwd".into();
        app.registry.panes[0].foreground_cwd = Some("/observed/cwd".into());
        app.registry.panes[0].home = "/retired/home".into();
        app.registry.panes[0].isolated_environment = false;
        app.registry.workspaces.push(Workspace {
            id: "history".into(),
            name: "History".into(),
            revision: 7,
            windows: vec![Window {
                id: "history-window".into(),
                name: "History terminal".into(),
                revision: 7,
                layout: Some(LayoutNode::Leaf {
                    pane_id: "focused-pane".into(),
                }),
            }],
        });
        app.state = Controller::new(&app.registry);
        publish_test_tree(app);
    }

    fn reopen_key(app: &mut App) -> Result<bool> {
        app.state.prefix = true;
        let mut event = key("KeyR");
        event.text = "R".into();
        event.modifiers = 1;
        app.key(event, &mut Vec::new(), size(), &[])
    }

    #[test]
    fn unavailable_confirmation_cancel_never_spawns_or_attaches_and_live_keys_still_flow() {
        let (mut app, received) = fixture();
        unavailable_fixture(&mut app);
        let before = serde_json::to_value(&app.registry).unwrap();
        let layout = app.layout_rects(size());
        let rects = app.rects(size());
        app.sync_views(size(), &layout, &rects, true).unwrap();
        assert!(!app.jobs.contains("attach:focused-pane"));
        assert!(app.active().is_none());
        reopen_key(&mut app).unwrap();
        assert!(matches!(
            app.state.form.as_ref().unwrap().kind,
            FormKind::ReopenPane { .. }
        ));
        assert!(app.management.is_empty());
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.state.form.is_none());
        assert_eq!(serde_json::to_value(&app.registry).unwrap(), before);
        assert!(received.try_recv().is_err());
        app.options.read_only = true;
        assert!(reopen_key(&mut app).is_err());
        assert!(app.state.form.is_none());
        assert!(app.management.is_empty());

        let (mut live, received) = fixture();
        attach_fixture(&mut live);
        assert!(reopen_key(&mut live).is_err());
        assert!(live.state.form.is_none());
        for name in ["Enter", "Escape"] {
            live.key(key(name), &mut Vec::new(), size(), &[]).unwrap();
            assert!(matches!(received.try_recv().unwrap(), Operation::Pane {
                request: PaneRequest::Key { event, .. }, ..
            } if event.key == name));
        }
    }
    #[test]
    fn modal_cancel_restores_sidebar_context_and_pending_submit_keeps_ownership() {
        let (mut app, captured) = fixture();
        unavailable_fixture(&mut app);
        app.enter_sidebar();
        app.tree.lock().unwrap().select(TreeTarget {
            owner: app.tree_owner(),
            node: TreeNode::Native(SidebarTarget::Workspace("history".into())),
        });
        app.synchronize_tree_focus();
        let focus = app.state.focused.clone();
        app.open_form(FormKind::RenameWorkspace, "name".into())
            .unwrap();
        app.leave_sidebar();
        app.state.form.as_mut().unwrap().pending = Some("accepted-request".into());
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.state.form.is_some());
        assert_eq!(app.overlays.keyboard_owner(), Some("ui:modal"));
        app.state.form.as_mut().unwrap().pending = None;
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.state.form.is_none());
        assert_eq!(app.state.focused, focus);
        assert!(app.state.sidebar.active);
        assert_eq!(
            app.state.sidebar.cursor,
            Some(SidebarTarget::Workspace("history".into()))
        );
        assert_eq!(app.overlays.keyboard_owner(), None);
        assert!(
            captured.try_recv().is_err(),
            "modal keys must not reach a native pane"
        );
    }

    #[test]
    fn confirmed_reopen_uses_client_shell_policy_and_explicit_directory_on_background_lane() {
        use std::{os::unix::net::UnixListener, thread};
        for (use_client_cwd, has_foreground_cwd) in [(false, true), (false, false), (true, true)] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("reopen.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut app, received) = fixture();
            let endpoint = Endpoint::unmanaged(&socket);
            app.socket = endpoint.clone();
            unavailable_fixture(&mut app);
            if !has_foreground_cwd {
                app.registry.panes[0].foreground_cwd = None;
            }
            app.spawn_defaults.as_mut().unwrap().argv =
                vec!["/client/configured-shell".into(), "--interactive".into()];
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let request = transport::test_wire::read_request(&mut stream).unwrap();
                transport::test_wire::write_response(
                    &mut stream,
                    &Response {
                        version: PROTOCOL_VERSION,
                        failure: None,
                        ok: false,
                        result: None,
                        error: Some("fixture rejected spawn".into()),
                    },
                )
                .unwrap();
                request
            });
            let before = serde_json::to_value(&app.registry).unwrap();
            reopen_key(&mut app).unwrap();
            if use_client_cwd {
                app.key(key("ArrowDown"), &mut Vec::new(), size(), &[])
                    .unwrap();
            }
            // A newer registry observation must not silently replace the
            // revision that the user confirmed.
            app.registry.workspaces[0].windows[0].revision = 9;
            app.key(key("Enter"), &mut Vec::new(), size(), &[]).unwrap();
            assert!(
                app.state
                    .form
                    .as_ref()
                    .is_some_and(|form| form.pending.is_some())
            );
            assert!(app.jobs.contains("manage:window:history-window"));
            assert_eq!(
                app.registry.workspaces[0].windows[0].layout.as_ref(),
                Some(&LayoutNode::Leaf {
                    pane_id: "focused-pane".into()
                })
            );
            let request = server.join().unwrap();
            let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
            let completions = jobs.finish().unwrap();
            assert_eq!(completions.len(), 1);
            assert!(completions[0].result.is_err());
            match request.operation {
                Operation::PaneReopen {
                    workspace_id,
                    window_id,
                    expected_revision,
                    pane_id,
                    spec,
                } => {
                    assert_eq!(workspace_id, "history");
                    assert_eq!(window_id, "history-window");
                    assert_eq!(expected_revision, 7);
                    assert_eq!(pane_id, "focused-pane");
                    assert_eq!(spec.argv, app.defaults().unwrap().argv);
                    assert_eq!(spec.home, app.defaults().unwrap().home);
                    assert_eq!(
                        spec.isolated_environment,
                        app.defaults().unwrap().isolated_environment
                    );
                    assert_eq!(
                        spec.cwd,
                        if use_client_cwd {
                            app.defaults().unwrap().cwd.clone()
                        } else if has_foreground_cwd {
                            PathBuf::from("/observed/cwd")
                        } else {
                            PathBuf::from("/recorded/cwd")
                        }
                    );
                }
                other => panic!("unexpected replacement operation: {other:?}"),
            }
            app.registry.workspaces[0].windows[0].revision = 7;
            assert_eq!(serde_json::to_value(&app.registry).unwrap(), before);
            assert!(received.try_recv().is_err());
        }
    }

    #[test]
    fn changed_selection_and_read_only_transition_reject_confirmation_before_mutation() {
        for read_only in [false, true] {
            let (mut app, received) = fixture();
            unavailable_fixture(&mut app);
            reopen_key(&mut app).unwrap();
            if read_only {
                app.options.read_only = true;
            } else {
                app.focus("focused-pane".into());
            }
            assert!(app.apply_form(size()).is_err());
            assert!(app.management.is_empty());
            assert!(!app.jobs.contains("manage:window:history-window"));
            assert!(received.try_recv().is_err());
        }
    }

    #[test]
    fn delayed_reopen_completion_never_steals_newer_selection_or_focuses_unprojected_record() {
        for (epoch_changed, still_projected) in [(true, true), (false, false), (false, true)] {
            let (mut app, _) = fixture();
            unavailable_fixture(&mut app);
            let mut neighbor = app.registry.panes[0].clone();
            neighbor.id = "neighbor".into();
            neighbor.status = PaneStatus::Running;
            app.registry.panes.push(neighbor);
            app.registry.workspaces[0].windows[0].layout = Some(split_leaf(
                app.registry.workspaces[0].windows[0].layout.take(),
                "focused-pane",
                LayoutNode::Leaf {
                    pane_id: "neighbor".into(),
                },
                Axis::Horizontal,
            ));
            let mut snapshot = app.registry.clone();
            let mut replacement = snapshot.panes[0].clone();
            replacement.id = "new-execution".into();
            replacement.status = PaneStatus::Running;
            snapshot.panes.push(replacement);
            snapshot.revision += 1;
            if still_projected {
                snapshot.workspaces[0].windows[0].layout = Some(split_leaf(
                    snapshot.workspaces[0].windows[0].layout.take(),
                    "focused-pane",
                    LayoutNode::Leaf {
                        pane_id: "new-execution".into(),
                    },
                    Axis::Horizontal,
                ));
            }
            let intent = ManagementIntent {
                epoch: app.selection_epoch,
                selection: None,
                created_directory: None,
                closing_in: None,
                jump: None,
            };
            if epoch_changed {
                app.focus("neighbor".into());
            }
            app.accept_management(
                management::Completion {
                    registry: snapshot,
                    selection: Some(management::Selection {
                        workspace: "history".into(),
                        window: "history-window".into(),
                        pane: "new-execution".into(),
                    }),
                },
                Some(intent),
            );
            assert_eq!(
                app.state.focused.as_deref(),
                Some(if epoch_changed {
                    "neighbor"
                } else if still_projected {
                    "new-execution"
                } else {
                    "focused-pane"
                })
            );
        }
    }

    #[test]
    fn read_only_split_is_rejected_without_sending_mutation() {
        let (mut app, received) = fixture();
        app.options.read_only = true;
        app.state.prefix = true;
        let mut event = key("KeyN");
        event.text = "n".into();
        assert!(app.key(event, &mut Vec::new(), size(), &[]).is_err());
        assert!(received.try_recv().is_err());
    }
    #[test]
    fn detach_never_sends_a_termination() {
        let (mut app, received) = fixture();
        app.state.prefix = true;
        let mut event = key("KeyD");
        event.text = "d".into();
        assert!(app.key(event, &mut Vec::new(), size(), &[]).unwrap());
        assert!(received.try_recv().is_err());
    }
    #[test]
    fn control_bracket_reaches_original_pane_with_balanced_key_lifecycle() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        for action in [KeyAction::Press, KeyAction::Release] {
            let mut event = key("BracketRight");
            event.modifiers = 2;
            event.text = if action == KeyAction::Press { "]" } else { "" }.into();
            event.action = action;
            assert!(!app.key(event, &mut io::sink(), size(), &[]).unwrap());
            assert!(matches!(
                received.try_recv().unwrap(),
                Operation::Pane {
                    pane_id,
                    request: PaneRequest::Key { view_id, event },
                } if pane_id == "focused-pane"
                    && view_id == "focused-view"
                    && event.key == "BracketRight"
                    && event.modifiers == 2
                    && event.action == action
            ));
        }
        assert!(app.held.is_empty());
    }
    #[test]
    fn removed_prefix_management_commands_do_not_mutate_or_open_sidebar_forms() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        for command in ["b", "S", "N", "r", "p", "X"] {
            physical_keys(&mut app, format!("\x02{command}").as_bytes()).unwrap();
            assert!(app.state.form.is_none(), "{command}");
            assert!(!app.state.sidebar.active, "{command}");
            assert!(!app.state.prefix, "{command}");
            assert!(received.try_recv().is_err(), "{command}");
        }
    }
    #[test]
    fn read_only_is_independent_of_visible_interactive_size_eligibility() {
        let (mut app, _received) = fixture();
        app.options.read_only = true;
        app.options.clipboard_policy = "deny".into();
        let spec = app.spec(size());
        assert!(spec.visible && spec.interactive);
        assert!(!spec.input && !spec.clipboard);
    }
    pub(super) fn attach_fixture(app: &mut App) {
        attach_named_fixture(app, "focused-pane", "focused-view");
    }
    pub(super) fn attach_named_fixture(app: &mut App, pane: &str, view: &str) {
        app.registry.panes.push(PaneInfo {
            id: pane.into(),
            workspace_id: None,
            window_id: None,
            title: "test shell".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: app.defaults().unwrap().cwd.clone(),
            foreground_cwd: None,
            harness: None,
            harness_status: None,
            project: None,
            home: app.defaults().unwrap().home.clone(),
            isolated_environment: true,
            harness_status_changed_at_ms: None,
        });
        let metadata = PaneSnapshot {
            pane_id: pane.into(),
            pid: None,
            revision: 1,
            snapshot_revision: 1,
            frame: None,
            image_refs: Vec::new(),
            resource_protocol: 1,
            writer: None,
            lifecycle: "running".into(),
            exit_code: None,
            error: None,
            program_status: Vec::new(),
            program_identity: None,
            events: Vec::new(),
            event_sequence: 0,
            size_owner: None,
            lease_generation: 0,
            color_overrides: None,
            views: Vec::new(),
            clipboard: None,
            selection: None,
            search: None,
            clipboard_pending: false,
            capabilities: PaneCapabilities {
                sixel: false,
                normalized_frames: true,
                native_mouse_reporting: true,
                clipboard_timeout_ms: 5000,
                view_timeout_ms: 5000,
                poll_wait_max_ms: 1000,
                row_deltas: true,
                scene_encodings: vec!["planus_v1".into()],
            },
        };
        app.views.insert(
            pane.into(),
            Attached {
                view: view.into(),
                spec: app.spec(size()),
                pump: Pump::capture(),
                metadata,
                clipboard_id: None,
                frame: Some(blank(size())),
                history: false,
                revision: 1,
                images: pane_scene::ViewImages::new(Arc::default()),
                transports: Vec::new(),
                queued_colors: None,
                retirement_requested: false,
                restore: RestorePhase::Active,
                retirement_policy: RetirementPolicy::Visible,
                retirement_focus_out: false,
                retirement_error: None,
            },
        );
        app.state.focused = Some(pane.into());
        app.notified_focus = Some((pane.into(), view.into()));
        app.focus_intent = Some(FocusIntent {
            pane: pane.into(),
            pending: false,
        });
    }

    #[test]
    fn queued_gui_hint_cannot_switch_windows_under_the_keyboard_sidebar() {
        for sidebar_active in [false, true] {
            let (mut app, _) = fixture();
            unavailable_fixture(&mut app);
            let query = String::from_utf8(app.colors.graphics.begin()).unwrap();
            let id = query
                .split_once("Gi=")
                .unwrap()
                .1
                .split(',')
                .next()
                .unwrap();
            assert!(
                app.colors
                    .graphics
                    .consume_tagged(format!("graphics;Gi={id};OK").as_bytes())
            );
            let pane = app.state.focused.clone().unwrap();
            let workspace = app.state.workspace.clone().unwrap();
            let original_window = app.state.window.clone().unwrap();
            attach_named_fixture(&mut app, &pane, "origin-view");
            app.state.sidebar.active = sidebar_active;
            let mut registry = app.registry.clone();
            registry.revision += 1;
            registry.workspaces[0].windows.push(Window {
                id: "gui-window".into(),
                name: "Graphical app".into(),
                revision: 1,
                layout: Some(LayoutNode::Graphical {
                    pane_id: "gui-pane".into(),
                }),
            });
            let revision = registry.revision;
            app.apply_registry_update(
                RegistryUpdate {
                    registry,
                    gui_selection: Some(bkpr_protocol::GuiSelection {
                        revision,
                        workspace_id: workspace,
                        from_pane: pane.clone(),
                        from_view: Some("origin-view".into()),
                        window_id: "gui-window".into(),
                        pane_id: "gui-pane".into(),
                    }),
                },
                true,
            );
            assert_eq!(app.registry.workspaces[0].windows.len(), 2);
            if sidebar_active {
                assert_eq!(app.state.window.as_deref(), Some(original_window.as_str()));
                assert_eq!(app.state.focused.as_deref(), Some(pane.as_str()));
                assert!(app.state.sidebar.active);
                assert!(app.layout_activation_pending.is_none());
            } else {
                assert_eq!(app.state.window.as_deref(), Some("gui-window"));
                assert_eq!(app.state.focused.as_deref(), Some("gui-pane"));
            }
        }
    }

    #[test]
    fn rejected_scene_keeps_metadata_frame_resources_and_clipboard_unchanged() {
        for invalid_baseline in [true, false] {
            let (mut app, _received) = fixture();
            attach_fixture(&mut app);
            let attached = app.views.get_mut("focused-pane").unwrap();
            attached.clipboard_id = Some("pending-request".into());
            attached.history = true;
            let before = attached.frame.clone().unwrap();
            let before_metadata = serde_json::to_value(&attached.metadata).unwrap();
            let mut next = before.clone();
            next.rows[0].cells[0].text = "λ".into();
            next.alternate_screen = true;
            let baseline = invalid_baseline.then(|| (0, Arc::new(before.clone())));
            let bytes = scene_wire::encode(&next, 2, baseline.as_ref(), 0, &[]).unwrap();
            let mut metadata = attached.metadata.clone();
            metadata.revision = 2;
            metadata.snapshot_revision += 1;
            metadata.lifecycle = "exited".into();
            if !invalid_baseline {
                metadata.image_refs.push(ImageKey {
                    id: 7,
                    generation: 9,
                });
            }
            let update = Snapshot {
                metadata,
                scene: Some(scene_wire::decode(&bytes).unwrap()),
                transports: Vec::new(),
                sequence: 2,
                held_as_of: 1,
            };
            assert!(attached.apply(update).is_err());
            assert_eq!(
                serde_json::to_value(&attached.metadata).unwrap(),
                before_metadata
            );
            assert_eq!(attached.revision, 1);
            assert_eq!(attached.frame.as_ref(), Some(&before));
            assert!(attached.history);
            assert_eq!(attached.clipboard_id.as_deref(), Some("pending-request"));
        }
    }

    fn physical_keys(app: &mut App, bytes: &[u8]) -> Result<()> {
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        for event in decode_input(&mut parser, demux.feed(bytes), false) {
            let key = match event {
                ClientEvent::Reply(packet) if packet.starts_with(b"key;") => {
                    app.key_events_report_releases = true;
                    kitty_key(&packet[4..])?
                }
                ClientEvent::Legacy(InputEvent::Key(key)) => {
                    app.key_events_report_releases = false;
                    key_event(key)
                }
                _ => panic!("expected physical keyboard event"),
            };
            assert!(!app.key(key, &mut Vec::new(), size(), &[])?);
        }
        Ok(())
    }
    #[test]
    fn kitty_modifier_transitions_and_repeats_preserve_prefix_until_percent_press() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        app.options.read_only = true;
        physical_keys(&mut app, b"\x1b[57442;5:1u\x1b[98;5:1u").unwrap();
        assert!(app.state.prefix);
        physical_keys(&mut app, b"\x1b[98;5:2u\x1b[98;5:3u\x1b[57442;1:3u").unwrap();
        assert!(app.state.prefix);
        physical_keys(
            &mut app,
            b"\x1b[57441;2:1u\x1b[57441;2:2u\x1b[97;2:2u\x1b[97;2:3u",
        )
        .unwrap();
        assert!(app.state.prefix);
        physical_keys(&mut app, b"\x1b[53:37;2:1;37u").unwrap_err();
        assert!(!app.state.prefix);
        assert!(app.state.suppressed.contains("Digit5"));
        assert!(received.try_recv().is_err());
        app.options.read_only = false;
        physical_keys(
            &mut app,
            b"\x1b[53:37;2:2;37u\x1b[53:37;2:3u\x1b[57441;1:3u",
        )
        .unwrap();
        assert!(
            received.try_recv().is_err(),
            "UI command repeat/release leaked to pane"
        );
        physical_keys(&mut app, b"\x1b[97;1:1;97u").unwrap();
        assert!(matches!(received.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. }
        } if pane_id == "focused-pane" && event.key == "KeyA" && event.text == "a"));
        assert!(received.try_recv().is_err());
    }
    #[test]
    fn kitty_double_prefix_queues_exactly_one_literal_control_b_lifecycle() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        physical_keys(
            &mut app,
            b"\x1b[98;5:1u\x1b[98;5:2u\x1b[98;5:3u\x1b[57442;1:3u",
        )
        .unwrap();
        assert!(app.state.prefix);
        assert!(received.try_recv().is_err());
        physical_keys(&mut app, b"\x1b[98;5:1u\x1b[98;5:2u\x1b[98;5:3u").unwrap();
        assert!(!app.state.prefix);
        for expected in [KeyAction::Press, KeyAction::Release] {
            assert!(matches!(received.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { view_id, event }
            } if pane_id == "focused-pane" && view_id == "focused-view"
                && event.key == "KeyB" && event.modifiers == 2 && event.action == expected));
        }
        assert!(
            received.try_recv().is_err(),
            "physical prefix repeat/release was forwarded twice"
        );
    }
    #[test]
    fn physical_sgr_sidebar_click_selects_the_rendered_workspace_row() {
        let (mut app, received) = fixture();
        app.registry.workspaces = vec![
            Workspace {
                id: "main".into(),
                name: "Main".into(),
                revision: 1,
                windows: vec![Window {
                    id: "main-window".into(),
                    name: "Main terminal".into(),
                    revision: 1,
                    layout: Some(LayoutNode::Split {
                        axis: Axis::Horizontal,
                        ratio: 500,
                        first: Box::new(LayoutNode::Leaf {
                            pane_id: "alpha".into(),
                        }),
                        second: Box::new(LayoutNode::Leaf {
                            pane_id: "beta".into(),
                        }),
                    }),
                }],
            },
            Workspace {
                id: "remote".into(),
                name: "Other workspace".into(),
                revision: 1,
                windows: Vec::new(),
            },
        ];
        app.registry.panes = ["alpha", "beta"]
            .into_iter()
            .map(|id| PaneInfo {
                id: id.into(),
                workspace_id: Some("main".into()),
                window_id: Some("main-window".into()),
                title: id.into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: app.defaults().unwrap().cwd.clone(),
                foreground_cwd: None,
                harness: None,
                harness_status: None,
                project: None,
                home: app.defaults().unwrap().home.clone(),
                isolated_environment: true,
                harness_status_changed_at_ms: None,
            })
            .collect();
        app.state = Controller::new(&app.registry);
        publish_test_tree(&mut app);
        let size = Size {
            cols: 100,
            rows: 36,
            cell_width: 9,
            cell_height: 18,
        };
        let rects = app.rects(size);
        let mut surface = UiSurface::new(size);
        let workspace_hits = crate::controller::tree_chrome(
            &mut surface,
            crate::controller::TreeChromeContext {
                native: crate::controller::ChromeContext {
                    size,
                    state: &app.state,
                    rects: &rects,
                    pane_graphics: &[],
                    guide_rows: 0,
                    hovered_pane: None,
                },
                tree: &app.tree.lock().unwrap(),
                active: app.tree_owner(),
                popup: None,
            },
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let row = surface
            .frame
            .rows
            .iter()
            .position(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("Other workspace")
            })
            .expect("target workspace is visible");
        let scene = Scene {
            size,
            surfaces: vec![Surface {
                palette: None,
                id: "ui:chrome",
                content: SurfaceContent::All,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                },
                frame: &surface.frame,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
            }],
        };
        let hits = scene.hit_map();
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        let bytes = format!("\x1b[<0;6;{}M\x1b[<0;6;{}m", row + 1, row + 1);
        for event in decode_input(&mut parser, demux.feed(bytes.as_bytes()), false) {
            let ClientEvent::Mouse {
                event,
                button,
                action,
            } = event
            else {
                panic!("expected physical SGR mouse event");
            };
            app.mouse(
                event,
                Some((button, action)),
                size,
                &rects,
                &workspace_hits,
                &hits,
            )
            .unwrap();
        }
        let SessionAction::Tree {
            target,
            action,
            size,
            preserve_hover,
        } = app.session_action.take().unwrap()
        else {
            panic!("expected tree action");
        };
        let TreeNode::Native(native) = target.node else {
            panic!("expected native target");
        };
        assert_eq!(target.owner, app.tree_owner());
        app.dispatch_tree_action(Some(&native), action, size, preserve_hover)
            .unwrap();
        assert_eq!(app.state.workspace.as_deref(), Some("remote"));
        assert!(
            received.try_recv().is_err(),
            "sidebar input leaked to a pane"
        );
    }
    struct PointerFixture {
        size: Size,
        rects: Vec<(String, Rect)>,
        hits: HitMap,
    }
    impl PointerFixture {
        fn new(app: &mut App) -> Self {
            attach_fixture(app);
            attach_named_fixture(app, "beta", "beta-view");
            // This fixture exercises application-owned pointer lifecycles;
            // selection cases explicitly opt out of native mouse reporting.
            for view in app.views.values_mut() {
                view.frame.as_mut().unwrap().mouse_reporting = true;
            }
            app.state.focused = Some("focused-pane".into());
            app.notified_focus = Some(("focused-pane".into(), "focused-view".into()));
            let size = Size {
                cols: 120,
                rows: 32,
                ..size()
            };
            let (_, body) = app.screen_geometry(size);
            let first = Rect {
                width: body.width / 2,
                ..body
            };
            let second = Rect {
                x: body.x + first.width,
                width: body.width - first.width,
                ..body
            };
            let rects: Vec<(String, Rect)> =
                vec![("focused-pane".into(), first), ("beta".into(), second)];
            let frame = blank(size);
            let mut surfaces = vec![Surface {
                palette: None,
                id: "ui:chrome",
                content: SurfaceContent::All,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                },
                frame: &frame,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
            }];
            for (pane, rect) in &rects {
                surfaces.push(Surface {
                    palette: None,
                    id: pane,
                    content: SurfaceContent::All,
                    rect: content(*rect),
                    frame: &frame,
                    selection: &[],
                    search: &[],
                    focused: false,
                    faint: false,
                });
            }
            let hits = Scene { size, surfaces }.hit_map();
            Self { size, rects, hits }
        }
        fn send(&self, app: &mut App, button: u8, x: u16, y: u16, release: bool) {
            self.try_send(app, button, x, y, release).unwrap();
        }
        fn try_send(&self, app: &mut App, button: u8, x: u16, y: u16, release: bool) -> Result<()> {
            let packet = format!(
                "\x1b[<{button};{};{}{}",
                x + 1,
                y + 1,
                if release { 'm' } else { 'M' }
            );
            let mut parser = InputParser::new();
            let mut demux = ReplyDemux::default();
            for event in decode_input(&mut parser, demux.feed(packet.as_bytes()), false) {
                let ClientEvent::Mouse {
                    event,
                    button,
                    action,
                } = event
                else {
                    panic!("expected decoded SGR mouse event");
                };
                app.mouse(
                    event,
                    Some((button, action)),
                    self.size,
                    &self.rects,
                    &[],
                    &self.hits,
                )?;
            }
            Ok(())
        }
    }
    pub(super) fn paint_test_toasts(app: &mut App, size: Size) {
        app.toasts.lock().unwrap().paint(
            size,
            toast::ToastLayout {
                max_width: 72,
                top_margin: 1,
                side_margin: 2,
                gap: 1,
                max_lines: 5,
            },
            &Theme::default(),
            window::PopupRim::Outline,
            |_, _, _| false,
        );
        app.settle_harness_hints();
    }
    pub(super) fn hint_pane(
        id: &str,
        kind: HarnessKind,
        pid: u32,
        birth: &str,
        durable_integration: Option<bool>,
    ) -> PaneInfo {
        PaneInfo {
            id: id.into(),
            workspace_id: None,
            window_id: None,
            title: "shell".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/work".into(),
            foreground_cwd: Some("/work".into()),
            harness: Some(HarnessInfo {
                kind,
                pid,
                birth: birth.into(),
                cwd: "/work".into(),
                managed: None,
                launch_selector: None,
                durable_integration,
                integration_resolved: true,
            }),
            harness_status: None,
            harness_status_changed_at_ms: None,
            project: None,
            home: "/work".into(),
            isolated_environment: false,
        }
    }
    fn toast_texts(app: &App) -> Vec<String> {
        app.toasts
            .lock()
            .unwrap()
            .cards()
            .map(|card| {
                card.surface
                    .frame
                    .rows
                    .iter()
                    .flat_map(|row| &row.cells)
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
            })
            .collect()
    }
    fn click_toast(app: &mut App, size: Size, x: u16, y: u16, release: bool) {
        let packet = format!(
            "\x1b[<0;{};{}{}",
            x + 1,
            y + 1,
            if release { 'm' } else { 'M' }
        );
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        for event in decode_input(&mut parser, demux.feed(packet.as_bytes()), false) {
            let ClientEvent::Mouse {
                event,
                button,
                action,
            } = event
            else {
                panic!("expected decoded SGR mouse event");
            };
            let hits = Scene {
                size,
                surfaces: Vec::new(),
            }
            .hit_map();
            app.mouse(event, Some((button, action)), size, &[], &[], &hits)
                .unwrap();
        }
    }

    #[test]
    fn physical_sgr_chord_releases_stay_with_toast_after_dismissal_or_expiry() {
        for expire in [false, true] {
            let (mut app, capture) = fixture();
            let pointer = PointerFixture::new(&mut app);
            app.notify("Chorded notice".into());
            paint_test_toasts(&mut app, pointer.size);
            let dismiss = {
                let toasts = app.toasts.lock().unwrap();
                let card = toasts.cards().next().unwrap();
                card.dismiss
            };
            pointer.send(&mut app, 0, dismiss.x, dismiss.y, false);
            pointer.send(&mut app, 2, dismiss.x, dismiss.y, false);
            assert!(app.toasts.lock().unwrap().pointer_captured());
            if expire {
                let mut toasts = app.toasts.lock().unwrap();
                let deadline = toasts.next_deadline().unwrap();
                toasts.expire(deadline);
            }
            pointer.send(&mut app, 0, dismiss.x, dismiss.y, true);
            assert!(app.toasts.lock().unwrap().is_empty());
            assert!(
                app.toasts.lock().unwrap().pointer_captured(),
                "secondary button remains held"
            );
            let native = content(pointer.rects[0].1);
            pointer.send(&mut app, 2, native.x + 2, native.y + 8, true);
            assert!(!app.toasts.lock().unwrap().pointer_captured());
            assert!(app.pointer_capture.is_none());
            assert!(capture.try_recv().is_err(), "consumed chord release leaked");
            pointer.send(&mut app, 0, native.x + 2, native.y + 8, false);
            pointer.send(&mut app, 0, native.x + 2, native.y + 8, true);
            let events = captured_mouse(&capture);
            assert_eq!(events.len(), 2, "subsequent native click was swallowed");
            assert_eq!(events[0].2.action, MouseAction::Press);
            assert_eq!(events[1].2.action, MouseAction::Release);
        }
    }

    #[test]
    fn title_sweep_restores_stable_selected_and_hover_ink_without_accumulation() {
        let now = Instant::now();
        for selected in [false, true] {
            let size = Size {
                cols: 32,
                rows: 1,
                cell_width: 9,
                cell_height: 18,
            };
            let rect = Rect {
                x: 3,
                y: 0,
                width: 24,
                height: 1,
            };
            let mut surface = UiSurface::new(size);
            surface.paint(
                size,
                vec![(rect, "A visible working title".into(), selected)],
                None,
            );
            let mut colors = ColorProbe {
                truecolor: true,
                foreground: Some([220, 230, 240]),
                background: Some([20, 30, 40]),
                ..Default::default()
            };
            colors.palette.insert(12, [210, 130, 220]);
            colors.palette.insert(3, [230, 180, 90]);
            let mut theme = Theme::default();
            crate::appearance::update_theme(&mut theme, &colors);
            surface.apply_theme(&theme, Role::Base, &[]);
            for cell in &mut surface.frame.rows[0].cells {
                cell.style.underline = 1; // Hover intent remains independent.
            }
            let baseline = surface.frame.clone();
            let mut projects = crate::project_colors::ProjectPalette::default();
            projects.update(&colors, 0);
            let title = ProjectSpan { rect, slot: None };
            let mut animation = SidebarTitleAnimation::new(now);
            animation.capture(&surface.frame, &[title], &theme, &projects, |_| false, now);
            assert!(animation.clock.next_deadline().is_some());
            assert!(animation.clock.advance(now + Duration::from_secs(1)));
            animation.apply(&mut surface.frame);
            assert_ne!(surface.frame, baseline);
            let first = surface.frame.clone();
            animation.apply(&mut surface.frame);
            assert_eq!(surface.frame, first, "No accumulated blends");
            for (cell, original) in surface.frame.rows[0]
                .cells
                .iter()
                .zip(&baseline.rows[0].cells)
            {
                assert_eq!(cell.text, original.text);
                assert_eq!(cell.width, original.width);
                assert_eq!(cell.style.inverse, original.style.inverse);
                assert_eq!(cell.style.underline, original.style.underline);
                if original.style.inverse {
                    assert_eq!(
                        cell.style.foreground_source,
                        original.style.foreground_source
                    );
                } else {
                    assert_eq!(
                        cell.style.background_source,
                        original.style.background_source
                    );
                }
            }
            animation.restore(&mut surface.frame);
            assert_eq!(
                surface.frame, baseline,
                "Stable style restored before cached paint/theme"
            );
            for (truecolor, covered, titles) in [
                (false, false, vec![title]),
                (true, true, vec![title]),
                (true, false, Vec::new()),
            ] {
                colors.truecolor = truecolor;
                projects.update(&colors, 0);
                animation.capture(&surface.frame, &titles, &theme, &projects, |_| covered, now);
                assert!(animation.clock.next_deadline().is_none());
                animation.apply(&mut surface.frame);
                assert_eq!(
                    surface.frame, baseline,
                    "Fallback/covered/offscreen is static"
                );
            }
        }
    }

    #[test]
    fn working_title_highlight_uses_each_project_hue_not_the_status_accent() {
        let now = Instant::now();
        let size = Size {
            cols: 24,
            rows: 1,
            cell_width: 9,
            cell_height: 18,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 1,
        };
        let mut colors = ColorProbe {
            truecolor: true,
            foreground: Some([230; 3]),
            background: Some([15; 3]),
            ..Default::default()
        };
        colors.palette.insert(3, [220, 200, 40]);
        colors.palette.insert(4, [220, 40, 60]);
        colors.palette.insert(5, [40, 200, 90]);
        let mut projects = crate::project_colors::ProjectPalette::default();
        projects.update(&colors, 2);
        let mut theme = Theme::default();
        crate::appearance::update_theme(&mut theme, &colors);
        for slot in 0..2 {
            let mut surface = UiSurface::new(size);
            surface.paint(size, vec![(rect, "working title".into(), false)], None);
            surface.apply_theme(&theme, Role::Base, &[]);
            let mut animation = SidebarTitleAnimation::new(now);
            animation.capture(
                &surface.frame,
                &[ProjectSpan {
                    rect,
                    slot: Some(slot),
                }],
                &theme,
                &projects,
                |_| false,
                now,
            );
            animation.clock.advance(now + Duration::from_millis(250));
            animation.apply(&mut surface.frame);
            let ink = surface.frame.rows[0].cells[2].style.foreground;
            assert!(
                u16::from(ink[slot as usize]) > u16::from(ink[1 - slot as usize]) + 20,
                "{ink:?}"
            );
        }
    }

    #[test]
    fn title_sweep_deadline_does_not_extend_other_presentation_deadlines() {
        let now = Instant::now();
        let animation = SidebarTitleAnimation::new(now);
        let deadline = now + Duration::from_millis(40);
        assert_eq!(animation.timeout(deadline, now), 40);
        assert_eq!(
            animation.timeout(deadline, deadline - Duration::from_nanos(1)),
            1
        );
        assert_eq!(animation.timeout(deadline, deadline), 0);
    }

    #[test]
    fn toast_deadline_is_event_owned_and_poll_timeout_rounds_up() {
        let (mut app, _) = fixture();
        assert_eq!(app.toast_timeout(1000, Instant::now()), 1000);
        app.toggle_chrome();
        let deadline = app.toasts.lock().unwrap().next_deadline().unwrap();
        for _ in 0..3 {
            paint_test_toasts(&mut app, size());
        }
        assert_eq!(app.toasts.lock().unwrap().next_deadline(), Some(deadline));
        assert_eq!(
            app.toast_timeout(1000, deadline - Duration::from_nanos(1)),
            1
        );
        assert_eq!(app.toast_timeout(1000, deadline), 0);
        {
            let mut toasts = app.toasts.lock().unwrap();
            assert!(toasts.expire(deadline));
            assert!(toasts.is_empty());
        }
        assert_eq!(app.toast_timeout(1000, deadline), 1000);
    }

    #[test]
    fn shared_toast_gesture_and_expiry_survive_session_switches_without_local_capture() {
        let (mut first, first_input) = fixture();
        let first_pointer = PointerFixture::new(&mut first);
        let (mut second, second_input) = fixture();
        let second_pointer = PointerFixture::new(&mut second);
        second.toasts = Arc::clone(&first.toasts);
        first.notify("Physical global notice".into());
        paint_test_toasts(&mut first, first_pointer.size);
        let (id, dismiss, deadline) = {
            let toasts = first.toasts.lock().unwrap();
            let card = toasts.cards().next().unwrap();
            (card.id, card.dismiss, toasts.next_deadline().unwrap())
        };
        first_pointer.send(&mut first, 0, dismiss.x, dismiss.y, false);
        first_pointer.send(&mut first, 2, dismiss.x, dismiss.y, false);
        assert!(first.pointer_capture.is_none());
        paint_test_toasts(&mut second, second_pointer.size);
        {
            let mut toasts = second.toasts.lock().unwrap();
            assert_eq!(toasts.cards().next().unwrap().id, id);
            assert_eq!(toasts.next_deadline(), Some(deadline));
            assert!(toasts.pointer_captured());
            toasts.expire(deadline);
            assert!(toasts.is_empty());
            assert!(toasts.pointer_captured());
        }
        let native = content(second_pointer.rects[0].1);
        second_pointer.send(&mut second, 0, native.x + 2, native.y + 8, true);
        assert!(second.toasts.lock().unwrap().pointer_captured());
        second_pointer.send(&mut second, 2, native.x + 2, native.y + 8, true);
        assert!(!second.toasts.lock().unwrap().pointer_captured());
        assert!(first.pointer_capture.is_none());
        assert!(second.pointer_capture.is_none());
        assert!(first_input.try_recv().is_err());
        assert!(second_input.try_recv().is_err());
        paint_test_toasts(&mut first, first_pointer.size);
        assert!(
            first.toasts.lock().unwrap().is_empty(),
            "expired notices must not revive"
        );
        let native = content(first_pointer.rects[0].1);
        first_pointer.send(&mut first, 0, native.x + 2, native.y + 8, false);
        first_pointer.send(&mut first, 0, native.x + 2, native.y + 8, true);
        assert_eq!(
            captured_mouse(&first_input).len(),
            2,
            "old App retained a stale UI capture"
        );
    }

    #[test]
    fn hidden_backend_completion_notifies_shared_queue_once_with_its_origin() {
        let (mut visible, _) = fixture();
        let (mut hidden, _) = fixture();
        hidden.namespace = (2, 7);
        hidden.backgrounded = true;
        hidden.notification_source = Some("session 1".into());
        hidden.tree = Arc::clone(&visible.tree);
        hidden.toasts = Arc::clone(&visible.toasts);
        hidden.diagnostics = Arc::clone(&visible.diagnostics);
        let visible_owner = visible.tree_owner();
        hidden.tree.lock().unwrap().reconcile(
            vec![
                metadata_session(&visible, visible_owner, SessionStatus::Online),
                metadata_session(&hidden, hidden.tree_owner(), SessionStatus::Online),
            ],
            visible_owner,
        );
        hidden.tree.lock().unwrap().reconcile(
            vec![metadata_session(
                &visible,
                visible_owner,
                SessionStatus::Online,
            )],
            visible_owner,
        );
        hidden
            .jobs
            .submit("hidden-job".into(), || bail!("background failure"))
            .unwrap();
        wait_background(&mut hidden, "hidden-job");
        paint_test_toasts(&mut visible, size());
        let deadline = {
            let toasts = visible.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            let text = toasts
                .cards()
                .next()
                .unwrap()
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .map(|cell| cell.text.as_str())
                .collect::<String>();
            assert!(text.contains("session 1"));
            assert!(toasts.cards().next().unwrap().action.is_some());
            let store = visible.diagnostics.lock().unwrap();
            let incident = store.get(store.latest().unwrap()).unwrap();
            assert!(incident.details.contains("hidden-job"));
            assert!(incident.details.contains("background failure"));
            toasts.next_deadline().unwrap()
        };
        hidden.complete_background().unwrap();
        paint_test_toasts(&mut hidden, size());
        {
            let mut toasts = hidden.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            assert_eq!(toasts.next_deadline(), Some(deadline));
            toasts.expire(deadline);
        }
        paint_test_toasts(&mut visible, size());
        paint_test_toasts(&mut hidden, size());
        assert!(visible.toasts.lock().unwrap().is_empty());
        assert!(hidden.toasts.lock().unwrap().is_empty());
    }

    #[test]
    fn toast_pointer_capture_does_not_steal_keyboard_or_dismiss_underlying_modal() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        app.copy_focused_selection().unwrap();
        capture.respond(serde_json::json!({"copied":false, "contents":[]}));
        let mut clipboard = Vec::new();
        app.selection_clipboard(&mut clipboard).unwrap();
        assert!(clipboard.is_empty());
        assert!(!app.toasts.lock().unwrap().is_empty());
        paint_test_toasts(&mut app, pointer.size);
        let (body, dismiss) = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().unwrap();
            (card.body, card.dismiss)
        };
        pointer.send(&mut app, 35, body.x, body.y, false);
        assert!(app.pointer_capture.is_none(), "hover must not capture");
        pointer.send(&mut app, 0, body.x, body.y, false);
        pointer.send(&mut app, 0, 0, pointer.size.rows - 1, true);
        assert!(!app.toasts.lock().unwrap().is_empty());
        assert!(capture.try_recv().is_err());
        app.key(key("KeyX"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.key == "KeyX"));
        app.open_form(FormKind::ProjectDetails, String::new())
            .unwrap();
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, false);
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, true);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.state.form.is_some());
        assert_eq!(app.overlays.keyboard_owner(), Some("ui:modal"));
        assert!(capture.try_recv().is_err());

        app.notify("Another notice".into());
        paint_test_toasts(&mut app, pointer.size);
        let dismiss = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().unwrap();
            card.dismiss
        };
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, false);
        {
            let mut toasts = app.toasts.lock().unwrap();
            assert!(toasts.pointer_captured());
            let deadline = toasts.next_deadline().unwrap();
            toasts.expire(deadline);
            assert!(toasts.is_empty());
        }
        pointer.send(&mut app, 0, 0, pointer.size.rows - 1, true);
        assert!(!app.toasts.lock().unwrap().pointer_captured());
        assert!(app.pointer_capture.is_none());
        assert!(app.state.form.is_some());
        assert!(capture.try_recv().is_err(), "expired toast release leaked");
    }

    #[test]
    fn toast_appearing_mid_native_or_divider_gesture_preserves_existing_owner() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let native = content(pointer.rects[0].1);
        pointer.send(&mut app, 0, native.x + 2, native.y + 8, false);
        app.notify("Appeared during native drag".into());
        paint_test_toasts(&mut app, pointer.size);
        let dismiss = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().unwrap();
            card.dismiss
        };
        pointer.send(&mut app, 32, dismiss.x, dismiss.y, false);
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, true);
        {
            let toasts = app.toasts.lock().unwrap();
            assert!(!toasts.is_empty());
            assert!(!toasts.pointer_captured());
        }
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|(pane, _, _)| pane == "focused-pane"));
        assert_eq!(events.last().unwrap().2.action, MouseAction::Release);

        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let divider = resize_divider(&app, pointer.size);
        pointer.send(&mut app, 0, divider.x, 3, false);
        assert!(matches!(app.pointer_capture, Some(PointerCapture::Resize)));
        app.notify("Appeared during divider drag".into());
        paint_test_toasts(&mut app, pointer.size);
        pointer.send(&mut app, 0, divider.x, 3, true);
        {
            let toasts = app.toasts.lock().unwrap();
            assert!(!toasts.is_empty());
            assert!(!toasts.pointer_captured());
        }
        assert!(!app.resize_capturing());
        assert!(!app.jobs.contains("manage:window:resize-window"));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn outside_modal_click_cancels_without_starting_a_native_gesture() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        app.open_form(FormKind::ProjectDetails, String::new())
            .unwrap();
        let placement = OverlayPlacement::centered(pointer.size, 30, 10);
        app.overlays
            .present("ui:modal", placement, OverlayPolicy::MODAL, None);
        let native = content(pointer.rects[0].1);
        pointer.send(&mut app, 0, native.x + 1, native.y + 1, false);
        assert!(app.state.form.is_none());
        pointer.send(&mut app, 0, native.x + 2, native.y + 2, true);
        assert!(
            captured_mouse(&capture).is_empty(),
            "dismissal press/release leaked through"
        );
    }
    fn captured_mouse(capture: &updates::Capture) -> Vec<(String, String, MouseEvent)> {
        let mut events = Vec::new();
        while let Ok(operation) = capture.try_recv() {
            if let Operation::Pane {
                pane_id,
                request: PaneRequest::Mouse { view_id, event },
            } = operation
            {
                events.push((pane_id, view_id, event));
            }
        }
        events
    }
    #[test]
    fn physical_drag_and_release_stay_in_original_pane_and_clip_to_its_edge() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 8, alpha.x + 2, alpha.y + 2, false);
        pointer.send(&mut app, 40, beta.x + 2, beta.y + 2, false);
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|(pane, view, _)| pane == "focused-pane" && view == "focused-view")
        );
        assert_eq!(events[0].2.action, MouseAction::Press);
        assert_eq!(events[1].2.action, MouseAction::Motion);
        let edge = mouse_position(alpha.width - 1, 2, alpha.size(pointer.size), size()).unwrap();
        assert_eq!(events[1].2.x.to_bits(), edge.0.to_bits());
        assert_eq!(events[1].2.y.to_bits(), edge.1.to_bits());
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        pointer.send(&mut app, 8, beta.x + 2, beta.y + 2, true);
        let released = captured_mouse(&capture);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].0, "focused-pane");
        assert_eq!(released[0].2.action, MouseAction::Release);
        assert_eq!(released[0].2.modifiers, 4);
        assert_eq!(released[0].2.x.to_bits(), edge.0.to_bits());
        assert!(app.pressed_pointers.borrow().is_empty());
        assert!(app.pointer_capture.is_none());
    }
    #[test]
    fn captured_gesture_clips_to_actual_frame_when_owner_size_is_smaller_than_projection() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        let actual = Size {
            cols: 10,
            rows: 6,
            ..size()
        };
        app.views.get_mut("focused-pane").unwrap().frame = Some(blank(actual));
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = true;
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        pointer.send(&mut app, 32, beta.x + 2, beta.y + 2, false);
        pointer.send(&mut app, 0, beta.x + 2, beta.y + 2, true);
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 3);
        let edge = mouse_position(actual.cols - 1, 2, alpha.size(pointer.size), actual).unwrap();
        assert!(
            events
                .iter()
                .all(|(pane, view, _)| pane == "focused-pane" && view == "focused-view")
        );
        assert_eq!(events[1].2.action, MouseAction::Motion);
        assert_eq!(events[2].2.action, MouseAction::Release);
        assert_eq!(events[1].2.x.to_bits(), edge.0.to_bits());
        assert_eq!(events[2].2.x.to_bits(), edge.0.to_bits());
        assert!(app.pressed_pointers.borrow().is_empty());
    }
    #[test]
    fn full_normal_budget_retains_physical_release_until_local_admission() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(captured_mouse(&capture).len(), 1);
        let mut held = (0..2048)
            .map(|_| {
                app.input
                    .reserve(Operation::Pane {
                        pane_id: "busy".into(),
                        request: PaneRequest::Key {
                            view_id: "busy-view".into(),
                            event: key("KeyA"),
                        },
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(
            pointer
                .try_send(&mut app, 0, beta.x + 2, beta.y + 2, true)
                .is_err()
        );
        assert!(app.pointer_capture.is_none());
        assert!(app.pressed_pointers.borrow()[0].release.is_some());
        assert!(app.flush_pointer_releases().is_err());
        assert!(capture.try_recv().is_err());
        held.pop();
        app.flush_pointer_releases().unwrap();
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "focused-pane");
        assert_eq!(events[0].2.action, MouseAction::Release);
        assert!(app.pressed_pointers.borrow().is_empty());
    }
    #[test]
    fn failed_release_admission_waits_for_accepted_deferred_press_before_completing_it() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        let held = (0..2047)
            .map(|_| {
                app.input
                    .reserve(Operation::Pane {
                        pane_id: "busy".into(),
                        request: PaneRequest::Key {
                            view_id: "busy-view".into(),
                            event: key("KeyA"),
                        },
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(
            pointer
                .try_send(&mut app, 0, alpha.x + 3, alpha.y + 2, true)
                .is_err()
        );
        drop(held);
        app.flush_pointer_releases().unwrap();
        assert!(
            capture.try_recv().is_err(),
            "release preceded its held press"
        );
        app.paste_reply(b"5522;type=read:status=DONE:pw=cHc=;")
            .unwrap();
        assert_eq!(captured_mouse(&capture)[0].2.action, MouseAction::Press);
        app.flush_pointer_releases().unwrap();
        let released = captured_mouse(&capture);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].2.action, MouseAction::Release);
        assert!(app.pressed_pointers.borrow().is_empty());
    }
    #[test]
    fn native_prefix_release_never_overtakes_accepted_paste_barrier_suffix() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(captured_mouse(&capture).len(), 1);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        for _ in 0..64 {
            pointer.send(&mut app, 32, alpha.x + 3, alpha.y + 2, false);
        }
        assert!(
            pointer
                .try_send(&mut app, 0, alpha.x + 3, alpha.y + 2, true)
                .is_err()
        );
        app.flush_pointer_releases().unwrap();
        assert!(
            capture.try_recv().is_err(),
            "release overtook accepted suffix"
        );
        app.paste_reply(b"5522;type=read:status=DONE:pw=cHc=;")
            .unwrap();
        app.flush_pointer_releases().unwrap();
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 65);
        assert!(
            events[..64]
                .iter()
                .all(|(_, _, event)| event.action == MouseAction::Motion)
        );
        assert_eq!(events[64].2.action, MouseAction::Release);
        assert!(app.pressed_pointers.borrow().is_empty());
    }
    #[test]
    fn completed_shell_key_release_is_not_forwarded_to_dead_or_new_execution() {
        for snapshot_first in [false, true] {
            let (mut app, capture) = fixture();
            let _pointer = PointerFixture::new(&mut app);
            let mut exit = key("KeyD");
            exit.modifiers = 2;
            app.key(exit.clone(), &mut Vec::new(), size(), &[]).unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { event, .. },
            } if pane_id == "focused-pane" && event.action == KeyAction::Press));
            if snapshot_first {
                app.views
                    .get_mut("focused-pane")
                    .unwrap()
                    .metadata
                    .lifecycle = "exited".into();
            } else {
                app.registry.panes[0].status = PaneStatus::Exited;
            }
            app.state.focused = Some("beta".into());
            exit.action = KeyAction::Release;
            app.key(exit, &mut Vec::new(), size(), &[]).unwrap();
            assert!(capture.try_recv().is_err());
            assert!(!app.held.contains_key("KeyD"));
            assert!(app.input_failures.is_empty());
            app.key(key("KeyA"), &mut Vec::new(), size(), &[]).unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { event, .. },
            } if pane_id == "beta" && event.action == KeyAction::Press));
            assert!(capture.try_recv().is_err());
        }
    }
    #[test]
    fn completed_shell_retirement_discards_pending_focus_but_detaches_and_keeps_peer_input() {
        for snapshot_first in [false, true] {
            let (mut app, capture) = fixture();
            let _pointer = PointerFixture::new(&mut app);
            // Completion can arrive after retirement captured a running focus.
            app.retire_view("focused-pane", true).unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                request: PaneRequest::Update { spec, .. }, ..
            } if !spec.visible && !spec.interactive && !spec.clipboard));
            if snapshot_first {
                app.views
                    .get_mut("focused-pane")
                    .unwrap()
                    .metadata
                    .lifecycle = "exited".into();
            } else {
                app.registry.panes[0].status = PaneStatus::Exited;
            }
            app.focus_out_pending
                .insert(("focused-pane".into(), "focused-view".into()));
            app.notify_focus().unwrap();
            assert!(capture.try_recv().is_err());
            app.retire_view("focused-pane", true).unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Detach { view_id },
            } if pane_id == "focused-pane" && view_id == "focused-view"));
            app.reap_retiring().unwrap();
            assert!(app.retiring.is_empty());
            assert!(app.input_failures.is_empty());
            assert!(app.view_failures.is_empty());
            app.state.focused = Some("beta".into());
            app.key(key("KeyA"), &mut Vec::new(), size(), &[]).unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Focus { focused: true, .. },
            } if pane_id == "beta"));
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { .. },
            } if pane_id == "beta"));
            assert!(capture.try_recv().is_err());
        }
    }
    #[test]
    fn pending_and_failed_retirement_never_block_unrelated_pane_input() {
        for completion in 0..3 {
            let (mut app, capture) = fixture();
            attach_fixture(&mut app);
            attach_named_fixture(&mut app, "beta", "beta-view");
            let attached = app.views.remove("focused-pane").unwrap();
            let (done, receipt) = mpsc::channel();
            app.retiring.push(RetiringView { attached, receipt });
            let rect = Rect {
                x: 0,
                y: 0,
                width: size().cols,
                height: size().rows,
            };
            let rects = vec![("focused-pane".into(), rect), ("beta".into(), rect)];
            app.sync_views(size(), &rects, &rects, true).unwrap();
            assert!(!app.jobs.contains("attach:focused-pane"));
            while let Ok(operation) = capture.try_recv() {
                assert!(matches!(operation, Operation::Pane { pane_id, .. } if pane_id == "beta"));
            }
            match completion {
                0 => done.send(Ok(())).unwrap(),
                1 => done
                    .send(Err(anyhow::anyhow!("fixture detach rejected")))
                    .unwrap(),
                _ => drop(done),
            }
            app.reap_retiring().unwrap();
            app.sync_views(size(), &rects, &rects, true).unwrap();
            if completion == 0 {
                assert!(app.jobs.contains("attach:focused-pane"));
                assert!(!app.view_failures.contains_key("focused-pane"));
            } else {
                assert!(!app.jobs.contains("attach:focused-pane"));
                assert!(app.view_failures.contains_key("focused-pane"));
            }
            app.key(key("KeyA"), &mut Vec::new(), size(), &[]).unwrap();
            assert!(matches!(
                capture.try_recv().unwrap(),
                Operation::Pane {
                    pane_id,
                    request: PaneRequest::Key { view_id, event },
                } if pane_id == "beta" && view_id == "beta-view" && event.action == KeyAction::Press
            ));
            assert!(capture.try_recv().is_err());
        }
    }
    #[test]
    fn retiring_pressed_view_queues_original_release_before_focus_and_detach() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 8, alpha.x + 2, alpha.y + 2, false);
        let press = captured_mouse(&capture).pop().unwrap().2;
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Mouse { view_id, event },
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == MouseAction::Release && event.button == press.button
            && event.modifiers == press.modifiers && event.x.to_bits() == press.x.to_bits()
            && event.y.to_bits() == press.y.to_bits()));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Update { spec, .. }, ..
        } if spec.input && !spec.visible && !spec.interactive && !spec.clipboard));
        app.notify_focus().unwrap();
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Focus { focused: false, .. },
                ..
            }
        ));
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Detach { .. },
                ..
            }
        ));
        app.reap_retiring().unwrap();
        pointer.send(&mut app, 8, beta.x + 2, beta.y + 2, true);
        assert!(
            capture.try_recv().is_err(),
            "physical release leaked to newly visible pane"
        );
        assert!(app.retiring.is_empty());
        assert_eq!(app.registry.panes[0].status, PaneStatus::Running);
    }
    #[test]
    fn empty_paste_listing_releases_suffix_and_unrelated_replies_keep_origin() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        app.enqueue(
            "focused-pane",
            PaneRequest::Key {
                view_id: "focused-view".into(),
                event: key("KeyA"),
            },
        )
        .unwrap();
        app.paste_reply(b"10;rgb:ffff/ffff/ffff").unwrap();
        assert_eq!(app.paste_target.as_ref().unwrap().0, "focused-pane");
        assert!(capture.try_recv().is_err());
        app.paste_reply(b"5522;type=read:status=DONE:pw=cHc=;")
            .unwrap();
        assert!(app.paste_offer.is_none() && app.paste_target.is_none());
        assert!(app.deferred.borrow().is_empty());
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.key == "KeyA"));
    }
    #[test]
    fn malformed_listing_drops_only_origin_suffix_and_never_invents_mouse_release() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, true);
        assert_eq!(app.deferred.borrow().len(), 2);
        assert!(app.pressed_pointers.borrow().is_empty());
        let error = app
            .paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<updates::InputRejected>()
                .unwrap()
                .0
                .not_dispatched,
            2
        );
        app.scope_input_result(Err(error)).unwrap();
        app.flush_pointer_releases().unwrap();
        assert!(capture.try_recv().is_err());
        assert!(
            app.enqueue(
                "focused-pane",
                PaneRequest::Key {
                    view_id: "focused-view".into(),
                    event: key("KeyB"),
                }
            )
            .is_err()
        );
        app.enqueue(
            "beta",
            PaneRequest::Key {
                view_id: "beta-view".into(),
                event: key("KeyB"),
            },
        )
        .unwrap();
        assert!(
            matches!(capture.try_recv().unwrap(), Operation::Pane { pane_id, .. } if pane_id == "beta")
        );
    }
    #[test]
    fn paste_failure_completes_queued_prefix_press_but_discards_deferred_release() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(captured_mouse(&capture).len(), 1);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        pointer.send(&mut app, 0, alpha.x + 3, alpha.y + 2, true);
        let failed = app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;");
        app.scope_input_result(failed).unwrap();
        app.flush_pointer_releases().unwrap();
        let events = captured_mouse(&capture);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "focused-pane");
        assert_eq!(events[0].2.action, MouseAction::Release);
        assert!(app.pressed_pointers.borrow().is_empty());
    }
    #[test]
    fn accepted_device_response_settles_before_eligibility_revoke() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        let mut pending = consent(false);
        pending.pane = "focused-pane".into();
        pending.view = "focused-view".into();
        pending.reservation = Some(
            app.input
                .reserve_response(&pending.pane, &pending.view, &pending.state.id)
                .unwrap(),
        );
        app.consent = Some(pending);
        app.finish_consent(ClipboardResponse {
            result: ClipboardResult::Success,
            contents: vec![ClipboardContent {
                mime: "application/octet-stream".into(),
                data: b"\0origin\xff".to_vec(),
            }],
            available: Vec::new(),
            remember: false,
        })
        .unwrap();
        app.retire_view("focused-pane", true).unwrap();
        assert!(app.views.contains_key("focused-pane"));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Clipboard { view_id, response, .. },
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && response.contents[0].data == b"\0origin\xff"));
        assert!(
            capture.try_recv().is_err(),
            "revocation overtook an accepted device response"
        );
        app.reap_responses();
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Update { .. },
                ..
            }
        ));
        app.retire_view("focused-pane", true).unwrap();
        capture.try_recv().unwrap();
        capture.try_recv().unwrap();
        app.reap_retiring().unwrap();
        assert!(app.retiring.is_empty());
    }
    #[test]
    fn retirement_compound_rejects_without_partial_focus_and_retries_only_local_intent() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        let mut held = (0..2047)
            .map(|_| {
                app.input
                    .reserve(Operation::Pane {
                        pane_id: "busy".into(),
                        request: PaneRequest::Key {
                            view_id: "busy-view".into(),
                            event: key("KeyA"),
                        },
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Update { .. },
                ..
            }
        ));
        assert!(app.retire_view("focused-pane", true).is_err());
        assert!(app.views.contains_key("focused-pane"));
        assert!(
            capture.try_recv().is_err(),
            "partial focus escaped failed compound admission"
        );
        held.pop();
        app.retire_view("focused-pane", true).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Focus { focused: false, .. },
                ..
            }
        ));
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Detach { .. },
                ..
            }
        ));
        app.reap_retiring().unwrap();
        assert!(app.retiring.is_empty());
    }
    #[test]
    fn only_views_that_can_still_update_wake_the_frontend() {
        use std::os::fd::AsRawFd;
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        let watched = |app: &App, wake: &std::os::unix::net::UnixStream| {
            app.wake_fds().any(|fd| fd.as_raw_fd() == wake.as_raw_fd())
        };
        assert!(watched(&app, &app.input.wake));
        assert!(watched(&app, &app.views["focused-pane"].pump.wake));
        app.views.get_mut("focused-pane").unwrap().spec.visible = false;
        assert!(!watched(&app, &app.views["focused-pane"].pump.wake));
        assert!(watched(&app, &app.input.wake));
    }

    fn wait_background(app: &mut App, key: &str) {
        while app.jobs.contains(key) {
            assert!(
                bkpr_unix::readable(&app.jobs.wake, Duration::from_secs(5)).unwrap(),
                "background completion did not wake UI"
            );
            app.complete_background().unwrap();
        }
    }
    #[test]
    fn newer_selection_intent_and_registry_snapshot_win_out_of_order_completions() {
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        app.registry.panes[0].workspace_id = Some("old".into());
        app.registry.panes[0].window_id = Some("old-window".into());
        let old = Workspace {
            id: "old".into(),
            name: "Old".into(),
            revision: 1,
            windows: vec![Window {
                id: "old-window".into(),
                name: "Old terminal".into(),
                revision: 1,
                layout: Some(LayoutNode::Leaf {
                    pane_id: "focused-pane".into(),
                }),
            }],
        };
        let new = Workspace {
            id: "new".into(),
            name: "New".into(),
            revision: 1,
            windows: vec![Window {
                id: "new-window".into(),
                name: "New terminal".into(),
                revision: 1,
                layout: Some(LayoutNode::Leaf {
                    pane_id: "new-pane".into(),
                }),
            }],
        };
        let older = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 3,
            workspaces: vec![old.clone()],
            panes: app.registry.panes.clone(),
        };
        let mut new_pane = app.registry.panes[0].clone();
        new_pane.id = "new-pane".into();
        new_pane.workspace_id = Some("new".into());
        new_pane.window_id = Some("new-window".into());
        let newer = RegistrySnapshot {
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 7,
            workspaces: vec![old, new],
            panes: vec![app.registry.panes[0].clone(), new_pane],
        };
        app.registry = older.clone();
        app.state = Controller::new(&app.registry);
        app.selection_epoch = 2;
        app.management.insert(
            "manage:old".into(),
            ManagementIntent {
                epoch: 1,
                selection: None,
                created_directory: None,
                closing_in: None,
                jump: None,
            },
        );
        app.management.insert(
            "manage:new".into(),
            ManagementIntent {
                epoch: 2,
                selection: None,
                created_directory: None,
                closing_in: None,
                jump: None,
            },
        );
        let (release, waiting) = mpsc::sync_channel(1);
        app.jobs
            .submit("manage:old".into(), move || {
                waiting.recv().unwrap();
                Ok(Background::Management(management::Completion {
                    registry: older,
                    selection: Some(management::Selection {
                        workspace: "old".into(),
                        window: "old-window".into(),
                        pane: "focused-pane".into(),
                    }),
                }))
            })
            .unwrap();
        app.jobs
            .submit("manage:new".into(), move || {
                Ok(Background::Management(management::Completion {
                    registry: newer,
                    selection: Some(management::Selection {
                        workspace: "new".into(),
                        window: "new-window".into(),
                        pane: "new-pane".into(),
                    }),
                }))
            })
            .unwrap();
        wait_background(&mut app, "manage:new");
        assert_eq!(app.state.workspace.as_deref(), Some("new"));
        release.send(()).unwrap();
        wait_background(&mut app, "manage:old");
        assert_eq!(app.state.workspace.as_deref(), Some("new"));
        assert_eq!(app.registry.revision, 7);
        assert_eq!(app.registry.workspaces.len(), 2);
    }
    #[test]
    fn selection_generation_advances_when_new_selection_job_is_admitted() {
        let (mut app, _) = fixture();
        app.manage(
            management::Command::Single(Operation::LayoutUpdate {
                workspace_id: "old".into(),
                window_id: "old-window".into(),
                expected_revision: 1,
                layout: None,
            }),
            Some(management::Selection {
                workspace: "old".into(),
                window: "old-window".into(),
                pane: "pane".into(),
            }),
        )
        .unwrap();
        assert_eq!(app.selection_epoch, 1);
        app.manage(
            management::Command::Create {
                name: Some("new".into()),
                spec: PaneSpawnSpec {
                    argv: vec!["/bin/sh".into()],
                    cwd: app.defaults().unwrap().cwd.clone(),
                    home: app.defaults().unwrap().home.clone(),
                    size: size(),
                    title: None,
                    isolated_environment: true,
                },
            },
            None,
        )
        .unwrap();
        assert_eq!(app.selection_epoch, 2);
    }
    fn scroll(capture: &updates::Capture, pane: &str, view: &str) -> i64 {
        match capture
            .try_recv()
            .expect("expected admitted history navigation")
        {
            Operation::Pane {
                pane_id,
                request: PaneRequest::Scroll { view_id, delta },
            } => {
                assert_eq!(pane_id, pane);
                assert_eq!(view_id, view);
                delta
            }
            other => panic!("history navigation dispatched application input: {other:?}"),
        }
    }

    #[test]
    fn history_navigation_does_not_capture_application_key_lifecycles_or_paste() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        physical_keys(&mut app, b"\x1b[5;2~").unwrap();
        assert!(scroll(&capture, "focused-pane", "focused-view") > 0);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .scrollback_offset = 12;
        for (name, expected) in [("ArrowUp", 1), ("ArrowDown", -1), ("Home", i64::MAX)] {
            app.key(key(name), &mut Vec::new(), size(), &[]).unwrap();
            assert_eq!(scroll(&capture, "focused-pane", "focused-view"), expected);
        }
        physical_keys(&mut app, b"\x1b[120;1:1u\x1b[120;1:2u\x1b[120;1:3u").unwrap();
        for action in [KeyAction::Press, KeyAction::Repeat, KeyAction::Release] {
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { view_id, event }
            } if pane_id == "focused-pane" && view_id == "focused-view"
                && event.key == "KeyX" && event.action == action));
        }
        physical_keys(&mut app, b"\x02\x02").unwrap();
        for action in [KeyAction::Press, KeyAction::Release] {
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { view_id, event }
            } if pane_id == "focused-pane" && view_id == "focused-view"
                && event.key == "KeyB" && event.modifiers == 2 && event.action == action));
        }
        app.paste("paste sentinel\nλ".into()).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Paste { view_id, data }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && data == "paste sentinel\nλ".as_bytes()));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn historical_paste_offer_keeps_its_original_target_when_focus_changes() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.enhanced_supported = Some(true);
        app.enter_history(&[]).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        app.state.focused = Some("other-pane".into());
        app.paste_reply(b"5522;type=read:status=DATA:pw=cHc=:mime=Lg==;dGV4dC9wbGFpbg==")
            .unwrap();
        app.paste_reply(b"5522;type=read:status=DONE:pw=cHc=;")
            .unwrap();
        let consent = app.consent.as_ref().unwrap();
        assert_eq!(consent.pane, "focused-pane");
        assert_eq!(consent.view, "focused-view");
        let mut host = Vec::new();
        app.clipboard(&mut host, false).unwrap();
        assert!(std::str::from_utf8(&host).unwrap().contains(":pw=cHc=;"));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn reaching_live_output_retires_history_context_and_hints() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.enter_history(&[]).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        for offset in [9, 0] {
            let attached = app.views.get_mut("focused-pane").unwrap();
            let mut next = attached.frame.clone().unwrap();
            next.scrollback_total = 400;
            next.scrollback_offset = offset;
            let revision = attached.revision + 1;
            let bytes = scene_wire::encode(&next, revision, None, 0, &[]).unwrap();
            let mut metadata = attached.metadata.clone();
            metadata.revision = revision;
            metadata.snapshot_revision += 1;
            attached
                .apply(Snapshot {
                    metadata,
                    scene: Some(scene_wire::decode(&bytes).unwrap()),
                    transports: Vec::new(),
                    sequence: revision,
                    held_as_of: revision - 1,
                })
                .unwrap();
            assert_eq!(app.focused_history(), offset != 0);
            assert_eq!(
                app.guide_context(),
                if offset == 0 {
                    crate::keyguide::Context::Application
                } else {
                    crate::keyguide::Context::History
                }
            );
        }
        app.enter_history(&[]).unwrap();
        let page = scroll(&capture, "focused-pane", "focused-view");
        app.scroll_history("focused-pane", -page, true).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        assert!(
            !app.focused_history(),
            "coalesced up/down retained scroll mode"
        );
    }

    #[test]
    fn all_live_return_keys_consume_their_lifecycle_without_an_application_enter_or_escape() {
        for name in ["Escape", "Enter", "End"] {
            let (mut app, capture) = fixture();
            attach_fixture(&mut app);
            app.enter_history(&[]).unwrap();
            scroll(&capture, "focused-pane", "focused-view");
            let event = key(name);
            app.key(event.clone(), &mut Vec::new(), size(), &[])
                .unwrap();
            assert_eq!(scroll(&capture, "focused-pane", "focused-view"), i64::MIN);
            for action in [KeyAction::Repeat, KeyAction::Release] {
                app.key(
                    KeyEvent {
                        action,
                        ..event.clone()
                    },
                    &mut Vec::new(),
                    size(),
                    &[],
                )
                .unwrap();
            }
            assert!(!app.focused_history());
            assert!(capture.try_recv().is_err());
        }
    }

    #[test]
    fn history_is_view_local_and_held_application_keys_still_release_at_their_origin() {
        let (mut app, capture) = fixture();
        let _pointer = PointerFixture::new(&mut app);
        app.key(key("KeyA"), &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        request: PaneRequest::Key { event, .. }, ..
    } if event.action == KeyAction::Press));
        app.enter_history(&[]).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        app.key(
            KeyEvent {
                action: KeyAction::Repeat,
                ..key("KeyA")
            },
            &mut Vec::new(),
            size(),
            &[],
        )
        .unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == KeyAction::Repeat));
        app.state.focused = Some("beta".into());
        app.notified_focus = Some(("beta".into(), "beta-view".into()));
        app.key(
            KeyEvent {
                action: KeyAction::Repeat,
                ..key("KeyA")
            },
            &mut Vec::new(),
            size(),
            &[],
        )
        .unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == KeyAction::Repeat));
        app.key(
            KeyEvent {
                action: KeyAction::Release,
                ..key("KeyA")
            },
            &mut Vec::new(),
            size(),
            &[],
        )
        .unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        pane_id, request: PaneRequest::Key { view_id, event }
    } if pane_id == "focused-pane" && view_id == "focused-view" && event.action == KeyAction::Release));
        assert!(!app.focused_history());
        app.key(key("KeyZ"), &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        pane_id, request: PaneRequest::Key { .. }
    } if pane_id == "beta"));
        app.state.focused = Some("focused-pane".into());
        app.notified_focus = Some(("focused-pane".into(), "focused-view".into()));
        assert!(app.focused_history());
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .scrollback_offset = 12;
        app.key(key("End"), &mut Vec::new(), size(), &[]).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        app.key(key("KeyQ"), &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.key == "KeyQ" && event.action == KeyAction::Press));
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .scrollback_offset = 0;
        assert!(!app.focused_history());
    }

    #[test]
    fn read_only_views_can_navigate_but_never_deliver_application_input() {
        let (mut app, capture) = fixture();
        app.options.read_only = true;
        attach_fixture(&mut app);
        physical_keys(&mut app, b"\x02s").unwrap();
        assert!(scroll(&capture, "focused-pane", "focused-view") > 0);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .scrollback_offset = 50;
        physical_keys(&mut app, b"\x1b[6;2~").unwrap();
        assert!(scroll(&capture, "focused-pane", "focused-view") < 0);
        physical_keys(&mut app, b"typing\r").unwrap();
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), i64::MIN);
        app.paste("blocked".into()).unwrap();
        assert!(capture.try_recv().is_err());
        assert!(!app.views["focused-pane"].spec.input);
    }

    #[test]
    fn existing_workspace_shortcuts_remain_available_while_a_view_inspects_history() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.registry.workspaces = ["first", "second"]
            .into_iter()
            .map(|id| Workspace {
                id: id.into(),
                name: id.into(),
                revision: 1,
                windows: if id == "first" {
                    vec![Window {
                        id: "first-window".into(),
                        name: "First terminal".into(),
                        revision: 1,
                        layout: Some(LayoutNode::Leaf {
                            pane_id: "focused-pane".into(),
                        }),
                    }]
                } else {
                    Vec::new()
                },
            })
            .collect();
        app.registry.panes[0].workspace_id = Some("first".into());
        app.registry.panes[0].window_id = Some("first-window".into());
        app.state = Controller::new(&app.registry);
        app.enter_history(&[]).unwrap();
        scroll(&capture, "focused-pane", "focused-view");
        physical_keys(&mut app, b"\x02]").unwrap();
        assert_eq!(app.state.workspace.as_deref(), Some("second"));
        physical_keys(&mut app, b"\x02[").unwrap();
        assert_eq!(app.state.workspace.as_deref(), Some("first"));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn physical_wheels_follow_exact_native_mouse_ownership_and_shift_override() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = false;
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 64, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), 3);

        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = true;
        pointer.send(&mut app, 64, alpha.x + 2, alpha.y + 2, false);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        request: PaneRequest::Mouse { event, .. }, ..
    } if event.button == MouseButton::WheelUp && event.modifiers == 0));
        pointer.send(&mut app, 68, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), 3);
        assert!(capture.try_recv().is_err());

        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .alternate_screen = true;
        pointer.send(&mut app, 65, alpha.x + 2, alpha.y + 2, false);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        request: PaneRequest::Mouse { event, .. }, ..
    } if event.button == MouseButton::WheelDown && event.modifiers == 0));
        pointer.send(&mut app, 68, alpha.x + 2, alpha.y + 2, false);
        physical_keys(&mut app, b"\x1b[5;2~").unwrap();
        assert!(!app.focused_history());
        assert!(
            capture.try_recv().is_err(),
            "alternate screen exposed primary history"
        );
    }

    #[test]
    fn unknown_native_mouse_ownership_never_intercepts_an_ordinary_wheel() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .metadata
            .capabilities
            .native_mouse_reporting = false;
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 64, alpha.x + 2, alpha.y + 2, false);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        request: PaneRequest::Mouse { event, .. }, ..
    } if event.button == MouseButton::WheelUp && event.modifiers == 0));
        assert!(!app.focused_history());
        pointer.send(&mut app, 68, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), 3);
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn read_only_wheel_history_needs_no_application_mouse_input_grant() {
        let (mut app, capture) = fixture();
        app.options.read_only = true;
        let pointer = PointerFixture::new(&mut app);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = false;
        assert!(!app.views["focused-pane"].spec.input);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 64, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), 3);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = true;
        pointer.send(&mut app, 64, alpha.x + 2, alpha.y + 2, false);
        assert!(capture.try_recv().is_err());
        pointer.send(&mut app, 68, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), 3);
    }

    #[test]
    fn history_navigation_preserves_accepted_pointer_release_and_paste_suffix_fifo() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, false);
        assert_eq!(captured_mouse(&capture).len(), 1);
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        app.enter_history(&[]).unwrap();
        pointer.send(&mut app, 0, alpha.x + 2, alpha.y + 2, true);
        physical_keys(&mut app, b"q").unwrap();
        assert!(capture.try_recv().is_err());
        app.paste_reply(b"5522;type=read:status=DONE:pw=cHc=;")
            .unwrap();
        assert!(scroll(&capture, "focused-pane", "focused-view") > 0);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
        request: PaneRequest::Mouse { event, .. }, ..
    } if event.action == MouseAction::Release));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.text == "q" && event.action == KeyAction::Press));
        assert!(capture.try_recv().is_err());
        assert!(app.pointer_capture.is_none());
        assert!(app.pressed_pointers.borrow().is_empty());
    }

    fn selected_metadata() -> SelectionSnapshot {
        SelectionSnapshot {
            active: true,
            dragging: false,
            rectangle: false,
            autoscroll: 0,
            spans: vec![SelectionSpan {
                row: 0,
                start: 0,
                end: 2,
            }],
        }
    }
    fn copy_contents(data: Vec<u8>) -> serde_json::Value {
        serde_json::json!({
            "copied": true,
            "contents": [ClipboardContent { mime: "text/plain".into(), data }],
        })
    }

    #[test]
    fn local_selection_respects_application_mouse_unknown_capability_and_shift_override() {
        for (known, reporting, shifted, history, read_only, selected) in [
            (true, true, false, false, false, false),
            (true, true, true, false, false, true),
            (false, false, false, false, false, false),
            (false, false, true, false, false, true),
            (true, false, false, false, false, true),
            (true, true, false, true, false, true),
            (true, false, false, false, true, true),
            (true, true, false, false, true, false),
        ] {
            let (mut app, capture) = fixture();
            app.options.read_only = read_only;
            app.options.clipboard_policy = "deny".into();
            let pointer = PointerFixture::new(&mut app);
            let attached = app.views.get_mut("focused-pane").unwrap();
            attached.metadata.capabilities.native_mouse_reporting = known;
            attached.frame.as_mut().unwrap().mouse_reporting = reporting;
            attached.history = history;
            let alpha = content(pointer.rects[0].1);
            let button = if shifted { 4 } else { 0 };
            pointer.send(&mut app, button, alpha.x + 2, alpha.y + 2, false);
            assert_eq!(
                matches!(app.pointer_capture, Some(PointerCapture::Selection(_))),
                selected
            );
            assert_eq!(
                !app.pressed_pointers.borrow().is_empty(),
                !selected && !read_only
            );
            pointer.send(&mut app, button, alpha.x + 3, alpha.y + 2, true);
            let application = captured_mouse(&capture);
            assert_eq!(!application.is_empty(), !selected && !read_only);
            assert!(app.pointer_capture.is_none());
            assert!(app.pressed_pointers.borrow().is_empty());
        }
    }

    #[test]
    fn read_only_selection_crosses_panes_and_chrome_without_retargeting_and_exports_exact_bytes() {
        let (mut app, capture) = fixture();
        app.options.read_only = true;
        let pointer = PointerFixture::new(&mut app);
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .mouse_reporting = false;
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        let source_rows = app.views["focused-pane"]
            .frame
            .as_ref()
            .unwrap()
            .rows
            .as_ptr();
        pointer.send(&mut app, 8, alpha.x + 2, alpha.y + 2, false);
        pointer.send(&mut app, 40, beta.x + 2, beta.y + 2, false);
        pointer.send(&mut app, 8, 0, 0, true);
        for _ in 0..3 {
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Select { view_id, .. },
            } if pane_id == "focused-pane" && view_id == "focused-view"));
        }
        assert!(
            matches!(capture.respond(copy_contents("é\n".as_bytes().to_vec())), Operation::Pane {
            pane_id, request: PaneRequest::CopySelection { view_id },
        } if pane_id == "focused-pane" && view_id == "focused-view")
        );
        let mut out = Vec::new();
        app.selection_clipboard(&mut out).unwrap();
        assert_eq!(out, b"\x1b]52;c;w6kK\x1b\\");
        assert!(!app.views["focused-pane"].spec.input);
        assert!(!app.views["focused-pane"].spec.clipboard);
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        assert!(app.pressed_pointers.borrow().is_empty());
        assert!(app.pointer_capture.is_none());
        assert_eq!(
            app.views["focused-pane"]
                .frame
                .as_ref()
                .unwrap()
                .rows
                .as_ptr(),
            source_rows
        );
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn delayed_copy_cannot_export_after_clear_new_selection_focus_roundtrip_or_view_retirement() {
        for change in 0..6 {
            let (mut app, capture) = fixture();
            let pointer = PointerFixture::new(&mut app);
            app.views
                .get_mut("focused-pane")
                .unwrap()
                .metadata
                .selection = Some(selected_metadata());
            app.copy_focused_selection().unwrap();
            match change {
                0 => app.clear_selection("focused-pane").unwrap(),
                1 => {
                    app.focus("beta".into());
                    app.focus("focused-pane".into());
                }
                2 => {
                    app.retire_view("focused-pane", true).unwrap();
                    assert!(app.views["focused-pane"].retirement_requested);
                }
                3 => app.views.get_mut("focused-pane").unwrap().view = "replacement-view".into(),
                4 => {
                    let alpha = content(pointer.rects[0].1);
                    pointer.send(&mut app, 4, alpha.x + 1, alpha.y + 1, false);
                }
                5 => app.selection_focus_lost(),
                _ => unreachable!(),
            }
            capture.respond(copy_contents(b"stale".to_vec()));
            let mut out = Vec::new();
            app.selection_clipboard(&mut out).unwrap();
            assert!(
                out.is_empty(),
                "stale selection exported for lifecycle change {change}"
            );
        }
    }

    #[test]
    fn copy_policy_empty_and_oversized_results_do_not_write_host_clipboard() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.options.clipboard_policy = "deny".into();
        app.copy_focused_selection().unwrap();
        assert!(capture.try_recv().is_err());
        app.options.clipboard_policy = "ask".into();
        for value in [
            serde_json::json!({"copied":false, "contents":[]}),
            copy_contents(vec![b'x'; MAX_INPUT_BYTES + 1]),
        ] {
            app.copy_focused_selection().unwrap();
            capture.respond(value);
            let mut out = Vec::new();
            app.selection_clipboard(&mut out).unwrap();
            assert!(out.is_empty());
        }
        assert!(app.input_failures.is_empty());
    }

    #[test]
    fn selection_escape_is_local_normal_typing_clears_and_held_releases_keep_origin() {
        let (mut app, capture) = fixture();
        let _pointer = PointerFixture::new(&mut app);
        app.key(key("KeyA"), &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Key { .. },
                ..
            }
        ));
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .metadata
            .selection = Some(selected_metadata());
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.selection_spans("focused-pane").is_empty());
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Select { event, .. }, ..
        } if event.action == SelectionAction::Clear));
        for action in [KeyAction::Repeat, KeyAction::Release] {
            let mut escape = key("Escape");
            escape.action = action;
            app.key(escape, &mut Vec::new(), size(), &[]).unwrap();
        }
        assert!(
            capture.try_recv().is_err(),
            "selection Escape leaked into application"
        );
        app.focus("beta".into());
        let mut release = key("KeyA");
        release.action = KeyAction::Release;
        app.key(release, &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. },
        } if pane_id == "focused-pane" && event.action == KeyAction::Release));
        app.views.get_mut("beta").unwrap().metadata.selection = Some(selected_metadata());
        app.notified_focus = Some(("beta".into(), "beta-view".into()));
        app.key(key("KeyQ"), &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Select { event, .. }, ..
        } if event.action == SelectionAction::Clear));
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { .. },
        } if pane_id == "beta"));
    }

    #[test]
    fn history_selection_escape_clears_selection_before_leaving_history() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        let view = app.views.get_mut("focused-pane").unwrap();
        view.history = true;
        view.metadata.selection = Some(selected_metadata());
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.focused_history());
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                request: PaneRequest::Select { .. },
                ..
            }
        ));
        assert!(capture.try_recv().is_err());
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert_eq!(scroll(&capture, "focused-pane", "focused-view"), i64::MIN);
    }

    #[test]
    fn autoscroll_deadline_exists_only_for_an_active_native_edge_drag() {
        let (mut app, capture) = fixture();
        app.options.clipboard_policy = "deny".into();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 4, alpha.x + 2, alpha.y + 2, false);
        app.selection_tick().unwrap();
        assert_eq!(app.selection_timeout(1000), 1000);
        let mut selection = selected_metadata();
        selection.dragging = true;
        selection.autoscroll = -1;
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .metadata
            .selection = Some(selection);
        app.selection_tick().unwrap();
        assert!(app.selection_timeout(1000) <= 15);
        pointer.send(&mut app, 4, 0, 0, true);
        app.selection_tick().unwrap();
        assert_eq!(app.selection_timeout(1000), 1000);
        while capture.try_recv().is_ok() {}
    }

    #[test]
    fn locally_rejected_selection_release_waits_for_capacity_once_and_stops_edge_ticks() {
        let (mut app, capture) = fixture();
        app.options.read_only = true;
        app.options.clipboard_policy = "deny".into();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        pointer.send(&mut app, 4, alpha.x + 2, alpha.y + 2, false);
        capture.try_recv().unwrap();
        let mut held = (0..2048)
            .map(|_| {
                app.input
                    .reserve(Operation::Pane {
                        pane_id: "busy".into(),
                        request: PaneRequest::Key {
                            view_id: "busy-view".into(),
                            event: key("KeyA"),
                        },
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(pointer.try_send(&mut app, 4, 0, 0, true).is_err());
        assert!(app.pointer_capture.is_none());
        assert_eq!(app.selection_timeout(1000), 1000);
        assert!(capture.try_recv().is_err());
        held.pop();
        app.flush_selection_release().unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Select { view_id, event },
        } if pane_id == "focused-pane" && view_id == "focused-view" && event.action == SelectionAction::Release));
        app.flush_selection_release().unwrap();
        assert!(capture.try_recv().is_err());
        assert!(app.pressed_pointers.borrow().is_empty());
    }

    #[test]
    fn clipboard_output_failure_is_unknown_not_reported_as_success_or_replayed() {
        struct BrokenHost;
        impl Write for BrokenHost {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "fixture host closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        app.copy_focused_selection().unwrap();
        capture.respond(copy_contents(b"exact bytes".to_vec()));
        let error = app.selection_clipboard(&mut BrokenHost).unwrap_err();
        assert!(error.to_string().contains("outcome unknown"));
        let mut next = Vec::new();
        app.selection_clipboard(&mut next).unwrap();
        assert!(next.is_empty());
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn focus_retirement_stops_edge_drag_without_export_or_late_release_in_another_pane() {
        let (mut app, capture) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 4, alpha.x + 2, alpha.y + 2, false);
        capture.try_recv().unwrap();
        let mut selection = selected_metadata();
        selection.dragging = true;
        selection.autoscroll = 1;
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .metadata
            .selection = Some(selection);
        app.selection_tick().unwrap();
        assert!(app.selection_timeout(1000) <= 15);
        app.selection_focus_lost();
        app.flush_selection_release().unwrap();
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Select { event, .. },
        } if pane_id == "focused-pane" && event.action == SelectionAction::Release));
        assert_eq!(app.selection_timeout(1000), 1000);
        pointer.send(&mut app, 4, beta.x + 2, beta.y + 2, true);
        let mut out = Vec::new();
        app.selection_clipboard(&mut out).unwrap();
        assert!(out.is_empty());
        assert!(
            capture.try_recv().is_err(),
            "retired selection release reached a different pane"
        );
        assert!(app.pointer_capture.is_none());
    }

    #[test]
    fn selection_cannot_start_in_letterbox_but_captured_drag_keeps_outside_coordinates() {
        let (mut app, capture) = fixture();
        app.options.read_only = true;
        app.options.clipboard_policy = "deny".into();
        let pointer = PointerFixture::new(&mut app);
        let alpha = content(pointer.rects[0].1);
        let native = Size {
            cols: 10,
            rows: 6,
            ..size()
        };
        app.views.get_mut("focused-pane").unwrap().frame = Some(blank(native));
        pointer.send(&mut app, 4, alpha.x + 12, alpha.y + 2, false);
        pointer.send(&mut app, 4, alpha.x + 12, alpha.y + 2, true);
        assert!(capture.try_recv().is_err());
        pointer.send(&mut app, 4, alpha.x + 2, alpha.y + 2, false);
        capture.try_recv().unwrap();
        pointer.send(&mut app, 36, alpha.x + 12, alpha.y + 8, false);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Select { event, .. }, ..
        } if event.action == SelectionAction::Drag && event.x > f32::from(native.cols) && event.y > f32::from(native.rows)));
        pointer.send(&mut app, 4, 0, 0, true);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            request: PaneRequest::Select { event, .. }, ..
        } if event.action == SelectionAction::Release && event.x < 0.0 && event.y < 0.0));
        assert!(app.pointer_capture.is_none());
        assert!(capture.try_recv().is_err());
    }

    fn resize_fixture(app: &mut App) -> PointerFixture {
        let mut pointer = PointerFixture::new(app);
        app.registry.workspaces = vec![
            Workspace {
                id: "resize".into(),
                name: "resize".into(),
                revision: 7,
                windows: vec![Window {
                    id: "resize-window".into(),
                    name: "Resize terminal".into(),
                    revision: 7,
                    layout: Some(LayoutNode::Split {
                        axis: Axis::Horizontal,
                        ratio: 500,
                        first: Box::new(LayoutNode::Leaf {
                            pane_id: "focused-pane".into(),
                        }),
                        second: Box::new(LayoutNode::Leaf {
                            pane_id: "beta".into(),
                        }),
                    }),
                }],
            },
            Workspace {
                id: "other".into(),
                name: "other".into(),
                revision: 2,
                windows: Vec::new(),
            },
        ];
        for pane in &mut app.registry.panes {
            pane.workspace_id = Some("resize".into());
            pane.window_id = Some("resize-window".into());
        }
        app.state = Controller::new(&app.registry);
        pointer.rects = app.rects(pointer.size);
        pointer
    }

    fn resize_divider(app: &App, size: Size) -> Rect {
        let mut splits = Vec::new();
        crate::tiling::dividers(
            app.registry.workspaces[0].windows[0].layout.as_ref(),
            app.screen_geometry(size).1,
            &mut splits,
        );
        splits[0].divider
    }

    fn read_resize_request(stream: &mut std::os::unix::net::UnixStream) -> Operation {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        transport::test_wire::read_request(stream)
            .unwrap()
            .operation
    }

    fn accept_resize_request(registry: &mut RegistrySnapshot, operation: &Operation) {
        let Operation::LayoutUpdate {
            workspace_id,
            window_id,
            expected_revision,
            layout,
        } = operation
        else {
            panic!("expected resize layout mutation");
        };
        let workspace = registry
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == *workspace_id)
            .unwrap();
        let window = workspace
            .windows
            .iter_mut()
            .find(|window| window.id == *window_id)
            .unwrap();
        assert_eq!(window.revision, *expected_revision);
        window.revision += 1;
        workspace.revision += 1;
        window.layout = layout.clone();
        registry.revision += 1;
    }

    fn resize_reply(stream: &mut std::os::unix::net::UnixStream, registry: &RegistrySnapshot) {
        transport::test_wire::write_response(
            stream,
            &Response {
                version: PROTOCOL_VERSION,
                failure: None,
                ok: true,
                result: Some(
                    serde_json::to_value(RegistryResult {
                        registry: registry.clone(),
                        created_panes: Default::default(),
                        pane_id: None,
                        workspace_id: None,
                        window_id: None,
                    })
                    .unwrap()
                    .into(),
                ),
                error: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn sidebar_drag_is_local_in_read_only_clients_and_consumes_the_entire_gesture() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        app.options.read_only = true;
        let before = serde_json::to_value(&app.registry).unwrap();
        let width = app.screen_geometry(pointer.size).0.width;
        pointer.send(&mut app, 35, width - 1, 3, false);
        assert!(app.sidebar_resize_hover);
        pointer.send(&mut app, 0, width - 1, 3, false);
        pointer.send(&mut app, 32, width - 1, 3, false);
        assert_eq!(app.screen_geometry(pointer.size).0.width, width);
        pointer.send(&mut app, 32, width + 8, 3, false);
        pointer.send(&mut app, 0, width + 8, 3, true);
        assert_eq!(app.screen_geometry(pointer.size).0.width, width + 9);
        assert!(app.pointer_capture.is_none());
        assert_eq!(serde_json::to_value(&app.registry).unwrap(), before);
        assert!(
            capture.try_recv().is_err(),
            "sidebar drag reached the backend"
        );
    }

    #[test]
    fn sidebar_drag_cancellation_tombstones_motion_and_release() {
        for escape in [false, true] {
            let (mut app, capture) = fixture();
            let pointer = resize_fixture(&mut app);
            let width = app.screen_geometry(pointer.size).0.width;
            pointer.send(&mut app, 0, width, 3, false);
            if escape {
                app.key(key("Escape"), &mut Vec::new(), pointer.size, &pointer.rects)
                    .unwrap();
            } else {
                app.host_focused = false;
            }
            pointer.send(&mut app, 32, width + 10, 3, false);
            pointer.send(&mut app, 0, width + 10, 3, true);
            assert_eq!(app.screen_geometry(pointer.size).0.width, width);
            assert!(app.pointer_capture.is_none());
            assert!(
                capture.try_recv().is_err(),
                "cancelled resize leaked native input"
            );
        }
    }

    #[test]
    fn resize_hover_obeys_modal_and_read_only_ownership_and_geometry_retirement() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let divider = resize_divider(&app, pointer.size);
        pointer.send(&mut app, 35, divider.x, 3, false);
        assert_eq!(app.resize_feedback(pointer.size), vec![divider]);
        app.overlays.present(
            "ui:modal",
            OverlayPlacement::centered(pointer.size, 30, 10),
            OverlayPolicy::MODAL,
            None,
        );
        pointer.send(&mut app, 35, divider.x, 3, false);
        assert!(app.resize_feedback(pointer.size).is_empty());
        app.overlays.remove("ui:modal");
        app.options.read_only = true;
        pointer.send(&mut app, 35, divider.x, 3, false);
        assert!(app.resize_feedback(pointer.size).is_empty());
        app.options.read_only = false;
        pointer.send(&mut app, 0, divider.x, 3, false);
        assert!(app.resize_capturing());
        app.state.sidebar.preferred_columns = Some(app.screen_geometry(pointer.size).0.width + 4);
        app.validate_resize(pointer.size);
        assert!(!app.resize_capturing());
        pointer.send(&mut app, 0, divider.x + 3, 5, true);
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn corner_pointer_drag_submits_both_axes_in_one_revision_guarded_layout() {
        use std::{os::unix::net::UnixListener, thread};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("corner.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let endpoint = Endpoint::unmanaged(&socket);
        let (mut app, capture) = fixture();
        app.socket = endpoint.clone();
        let mut pointer = resize_fixture(&mut app);
        let mut gamma = app.registry.panes[0].clone();
        gamma.id = "gamma".into();
        app.registry.panes.push(gamma);
        if let Some(LayoutNode::Split { first, .. }) =
            &mut app.registry.workspaces[0].windows[0].layout
        {
            **first = LayoutNode::Split {
                axis: Axis::Vertical,
                ratio: 500,
                first: Box::new(LayoutNode::Leaf {
                    pane_id: "focused-pane".into(),
                }),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: "gamma".into(),
                }),
            };
        }
        pointer.rects = app.rects(pointer.size);
        let mut splits = Vec::new();
        crate::tiling::dividers(
            app.registry.workspaces[0].windows[0].layout.as_ref(),
            app.screen_geometry(pointer.size).1,
            &mut splits,
        );
        let (x, y) = (splits[0].divider.x, splits[1].divider.y - 2);
        pointer.send(&mut app, 35, x, y, false);
        assert_eq!(
            app.resize_feedback(pointer.size),
            vec![splits[0].divider, splits[1].divider]
        );
        pointer.send(&mut app, 0, x, y, false);
        pointer.send(&mut app, 32, x, y, false);
        assert!(
            !app.jobs.contains("manage:window:resize-window"),
            "near-edge press jumped"
        );
        let mut registry = app.registry.clone();
        let (observed, requests) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let operation = read_resize_request(&mut stream);
            accept_resize_request(&mut registry, &operation);
            observed.send(operation).unwrap();
            resize_reply(&mut stream, &registry);
        });
        pointer.send(&mut app, 32, x + 4, y + 3, false);
        pointer.send(&mut app, 0, x + 4, y + 3, true);
        let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            request,
            Operation::LayoutUpdate {
                expected_revision: 7,
                ..
            }
        ));
        wait_background(&mut app, "manage:window:resize-window");
        app.flush_resize().unwrap();
        server.join().unwrap();
        let mut resized = Vec::new();
        crate::tiling::dividers(
            app.registry.workspaces[0].windows[0].layout.as_ref(),
            app.screen_geometry(pointer.size).1,
            &mut resized,
        );
        assert_eq!(resized[0].divider.x, splits[0].divider.x + 4);
        assert_eq!(resized[1].divider.y, splits[1].divider.y + 3);
        assert_eq!(app.registry.workspaces[0].windows[0].revision, 8);
        assert!(!app.resize_capturing());
        assert!(
            capture.try_recv().is_err(),
            "corner drag leaked application mouse input"
        );
    }

    #[test]
    fn resize_coalesces_keyboard_repeats_and_captured_sidebar_release_after_inflight_commit() {
        use std::{os::unix::net::UnixListener, thread};
        for drag in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("resize.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut app, capture) = fixture();
            let endpoint = Endpoint::unmanaged(&socket);
            app.socket = endpoint.clone();
            let pointer = resize_fixture(&mut app);
            let initial = resize_divider(&app, pointer.size);
            let mut registry = app.registry.clone();
            let (observed, requests) = mpsc::channel();
            let (release, blocked) = mpsc::channel();
            let server = thread::spawn(move || {
                for index in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let operation = read_resize_request(&mut stream);
                    observed.send(operation.clone()).unwrap();
                    if index == 0 {
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    accept_resize_request(&mut registry, &operation);
                    resize_reply(&mut stream, &registry);
                }
            });
            if drag {
                pointer.send(&mut app, 0, initial.x, 3, false);
                pointer.send(&mut app, 32, initial.x + 3, 3, false);
            } else {
                app.state.prefix = true;
                let mut enter = key("KeyE");
                enter.text = "e".into();
                app.key(enter, &mut Vec::new(), pointer.size, &pointer.rects)
                    .unwrap();
                app.key(
                    key("ArrowRight"),
                    &mut Vec::new(),
                    pointer.size,
                    &pointer.rects,
                )
                .unwrap();
            }
            let first = requests.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                first,
                Operation::LayoutUpdate {
                    expected_revision: 7,
                    ..
                }
            ));
            if drag {
                pointer.send(&mut app, 32, initial.x + 8, 5, false);
                // The release itself supplies the final desired point, even
                // outside the tile area and while the first CAS is blocked.
                pointer.send(&mut app, 0, 0, 5, true);
                assert!(app.pointer_capture.is_none());
            } else {
                let mut shifted = key("ArrowRight");
                shifted.modifiers = 1;
                app.key(
                    shifted.clone(),
                    &mut Vec::new(),
                    pointer.size,
                    &pointer.rects,
                )
                .unwrap();
                shifted.action = KeyAction::Repeat;
                app.key(shifted, &mut Vec::new(), pointer.size, &pointer.rects)
                    .unwrap();
                app.key(key("Enter"), &mut Vec::new(), pointer.size, &pointer.rects)
                    .unwrap();
                for action in [KeyAction::Repeat, KeyAction::Release] {
                    let mut tail = key("ArrowRight");
                    tail.modifiers = 1;
                    tail.action = action;
                    app.key(tail, &mut Vec::new(), pointer.size, &pointer.rects)
                        .unwrap();
                }
            }
            assert!(!app.resize_capturing());
            assert!(
                requests.try_recv().is_err(),
                "raw motion submitted another CAS"
            );
            release.send(()).unwrap();
            wait_background(&mut app, "manage:window:resize-window");
            app.validate_resize(pointer.size);
            app.flush_resize().unwrap();
            let second = requests.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                second,
                Operation::LayoutUpdate {
                    expected_revision: 8,
                    ..
                }
            ));
            wait_background(&mut app, "manage:window:resize-window");
            server.join().unwrap();
            assert_eq!(app.registry.workspaces[0].windows[0].revision, 9);
            let final_divider = resize_divider(&app, pointer.size);
            if drag {
                let mut final_rects = Vec::new();
                layout_rects(
                    app.registry.workspaces[0].windows[0].layout.as_ref(),
                    app.screen_geometry(pointer.size).1,
                    &mut final_rects,
                );
                let pane = final_rects
                    .iter()
                    .find(|(id, _)| id == "focused-pane")
                    .unwrap()
                    .1;
                let native = content(pane);
                assert_eq!(native.width, 1, "clamp must preserve a native input column");
                assert!(native.x > pane.x && native.x + native.width < pane.x + pane.width);
                assert!(
                    !final_divider.contains(native.x, native.y),
                    "resize hit covers the surviving native column"
                );
            } else {
                assert_eq!(final_divider.x, initial.x + 11);
            }
            assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
            assert!(
                capture.try_recv().is_err(),
                "resize input leaked to an application"
            );
        }
    }

    #[test]
    fn rejected_unknown_and_inconsistent_resize_results_never_rebase_pending_intent() {
        use std::{os::unix::net::UnixListener, thread};
        for outcome in ["conflict", "lost", "inconsistent"] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("resize.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut app, capture) = fixture();
            let endpoint = Endpoint::unmanaged(&socket);
            app.socket = endpoint.clone();
            let pointer = resize_fixture(&mut app);
            let before = app.registry.workspaces[0].windows[0].layout.clone();
            let mut registry = app.registry.clone();
            let (accepted, dispatched) = mpsc::channel();
            let (release, blocked) = mpsc::channel();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let operation = read_resize_request(&mut stream);
                accepted.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                match outcome {
                    "conflict" => {
                        transport::test_wire::write_response(
                            &mut stream,
                            &Response {
                                version: PROTOCOL_VERSION,
                                failure: None,
                                ok: false,
                                result: None,
                                error: Some("window revision conflict".into()),
                            },
                        )
                        .unwrap();
                    }
                    "inconsistent" => {
                        registry.workspaces[0].revision += 1;
                        registry.revision += 1;
                        resize_reply(&mut stream, &registry);
                    }
                    "lost" => accept_resize_request(&mut registry, &operation),
                    _ => unreachable!(),
                }
            });
            app.begin_keyboard_resize(pointer.size).unwrap();
            app.key(
                key("ArrowRight"),
                &mut Vec::new(),
                pointer.size,
                &pointer.rects,
            )
            .unwrap();
            dispatched.recv_timeout(Duration::from_secs(5)).unwrap();
            app.key(
                key("ArrowRight"),
                &mut Vec::new(),
                pointer.size,
                &pointer.rects,
            )
            .unwrap();
            app.key(key("Enter"), &mut Vec::new(), pointer.size, &pointer.rects)
                .unwrap();
            release.send(()).unwrap();
            wait_background(&mut app, "manage:window:resize-window");
            server.join().unwrap();
            app.flush_resize().unwrap();
            assert!(!app.jobs.contains("manage:window:resize-window"));
            assert!(!app.resize_capturing());
            assert_eq!(app.registry.workspaces[0].windows[0].layout, before);
            assert!(capture.try_recv().is_err());
        }
    }

    #[test]
    fn resize_retirement_consumes_pointer_tail_and_preserves_accepted_app_key_release() {
        for reason in [
            "focus",
            "workspace",
            "geometry",
            "modal",
            "modal-prefix",
            "host",
            "read-only",
        ] {
            let (mut app, capture) = fixture();
            let pointer = resize_fixture(&mut app);
            app.key(key("KeyA"), &mut Vec::new(), pointer.size, &pointer.rects)
                .unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { event, .. }
            } if pane_id == "focused-pane" && event.action == KeyAction::Press));
            let divider = resize_divider(&app, pointer.size);
            pointer.send(&mut app, 0, divider.x, 3, false);
            assert!(matches!(app.pointer_capture, Some(PointerCapture::Resize)));
            let mut new_size = pointer.size;
            match reason {
                "focus" => app.focus("beta".into()),
                "workspace" => app.switch("other".into()),
                "geometry" => new_size.cols += 1,
                "modal" => app.state.open(FormKind::ProjectDetails, String::new()),
                "modal-prefix" => {
                    let mut prefix = key("KeyB");
                    prefix.modifiers = 2;
                    app.key(prefix, &mut Vec::new(), pointer.size, &pointer.rects)
                        .unwrap();
                    let mut details = key("KeyI");
                    details.text = "i".into();
                    app.key(details, &mut Vec::new(), pointer.size, &pointer.rects)
                        .unwrap();
                    assert!(app.state.form.is_some());
                }
                "host" => app.host_focused = false,
                "read-only" => app.options.read_only = true,
                _ => unreachable!(),
            }
            app.validate_resize(new_size);
            assert!(!app.resize_capturing(), "{reason}");
            assert!(matches!(app.pointer_capture, Some(PointerCapture::Ui)));
            pointer.send(&mut app, 32, divider.x + 5, 3, false);
            pointer.send(&mut app, 0, pointer.size.cols - 1, 5, true);
            let mut release = key("KeyA");
            release.action = KeyAction::Release;
            app.key(release, &mut Vec::new(), new_size, &pointer.rects)
                .unwrap();
            assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
                pane_id, request: PaneRequest::Key { event, .. }
            } if pane_id == "focused-pane" && event.action == KeyAction::Release));
            assert!(capture.try_recv().is_err(), "{reason}: pointer tail leaked");
            assert!(!app.jobs.contains("manage:window:resize-window"));
        }
    }

    #[test]
    fn resize_read_only_modal_and_no_matching_axis_do_not_admit_layout_mutations() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let divider = resize_divider(&app, pointer.size);
        app.options.read_only = true;
        app.state.prefix = true;
        let mut enter = key("KeyE");
        enter.text = "e".into();
        app.dispatch_key(enter, &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(!app.resize_capturing());
        assert!(pointer.try_send(&mut app, 0, divider.x, 3, false).is_err());
        pointer.send(&mut app, 0, divider.x, 3, true);
        app.options.read_only = false;
        app.state.open(FormKind::ProjectDetails, String::new());
        pointer.send(&mut app, 0, divider.x, 3, false);
        pointer.send(&mut app, 0, divider.x + 8, 3, true);
        assert!(!app.resize_capturing());
        app.state.cancel();
        app.state.reconcile(&app.registry);
        pointer.send(&mut app, 0, divider.x, 3, false);
        pointer.send(&mut app, 0, divider.x, 3, true);
        assert!(!app.jobs.contains("manage:window:resize-window"));
        app.begin_keyboard_resize(pointer.size).unwrap();
        app.key(
            key("ArrowUp"),
            &mut Vec::new(),
            pointer.size,
            &pointer.rects,
        )
        .unwrap();
        app.key(key("Escape"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(!app.resize_capturing());
        assert!(!app.jobs.contains("manage:window:resize-window"));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn resize_registry_observation_preserves_other_workspaces_and_retires_foreign_target_updates() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        app.begin_keyboard_resize(pointer.size).unwrap();
        let mut unrelated = app.registry.clone();
        unrelated.revision += 1;
        unrelated.workspaces[1].revision += 1;
        unrelated.workspaces[1].name = "renamed elsewhere".into();
        app.observe_resize(&unrelated);
        app.registry = unrelated;
        app.validate_resize(pointer.size);
        assert!(app.resize_capturing());
        let mut foreign = app.registry.clone();
        foreign.revision += 1;
        foreign.workspaces[0].windows[0].revision += 1;
        if let Some(LayoutNode::Split { ratio, .. }) = &mut foreign.workspaces[0].windows[0].layout
        {
            *ratio = 700;
        }
        app.observe_resize(&foreign);
        app.registry = foreign;
        app.validate_resize(pointer.size);
        assert!(!app.resize_capturing());
        assert!(!app.jobs.contains("manage:window:resize-window"));
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn native_pointer_release_keeps_original_app_view_while_keyboard_resize_captures_keys() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let alpha = content(pointer.rects[0].1);
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 0, alpha.x + 2, 3, false);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Mouse { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == MouseAction::Press));
        app.begin_keyboard_resize(pointer.size).unwrap();
        app.key(key("KeyZ"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        pointer.send(&mut app, 0, beta.x + 2, 3, true);
        assert!(matches!(capture.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Mouse { view_id, event }
        } if pane_id == "focused-pane" && view_id == "focused-view"
            && event.action == MouseAction::Release));
        assert!(app.resize_capturing());
        app.key(key("Escape"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(capture.try_recv().is_err());
        assert!(app.held.is_empty());
    }
    #[test]
    fn modal_targets_do_not_follow_registry_driven_focus_or_workspace_replacement() {
        let (mut app, _) = fixture();
        unavailable_fixture(&mut app);
        let original = app.state.focused.clone().unwrap();
        app.open_form(FormKind::RenamePane, "renamed".into())
            .unwrap();
        let mut replacement = app
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == original)
            .unwrap()
            .clone();
        replacement.id = "replacement-pane".into();
        replacement.status = PaneStatus::Running;
        app.registry
            .panes
            .iter_mut()
            .find(|pane| pane.id == original)
            .unwrap()
            .status = PaneStatus::Exited;
        app.registry.panes.push(replacement);
        app.registry.workspaces[0].windows[0].layout = Some(LayoutNode::Leaf {
            pane_id: "replacement-pane".into(),
        });
        app.state.reconcile(&app.registry);
        assert_eq!(app.state.focused.as_deref(), Some("replacement-pane"));
        let target = app.state.form.as_ref().unwrap().target.as_ref();
        assert_eq!(app.form_pane(target).unwrap(), original);

        let (mut app, _) = fixture();
        unavailable_fixture(&mut app);
        app.open_form(FormKind::RenameWorkspace, "renamed".into())
            .unwrap();
        app.registry.workspaces[0].id = "replacement-workspace".into();
        app.state.reconcile(&app.registry);
        assert_eq!(
            app.state.workspace.as_deref(),
            Some("replacement-workspace")
        );
        let target = app.state.form.as_ref().unwrap().target.as_ref();
        assert!(app.form_workspace(target).is_err());
    }
    #[test]
    fn legacy_control_space_owns_sidebar_navigation_instead_of_native_input() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        physical_keys(&mut app, b"\0").unwrap();
        assert!(
            app.state.sidebar.active,
            "native event: {:?}",
            received.try_recv()
        );
        physical_keys(&mut app, b"j").unwrap();
        assert!(received.try_recv().is_err());
    }
    #[test]
    fn activation_selects_the_authoritative_owner_window_without_borrowing_its_layout() {
        let (mut app, capture) = fixture();
        unavailable_fixture(&mut app);
        let mut hidden = app.registry.panes[0].clone();
        hidden.id = "hidden-pane".into();
        hidden.status = PaneStatus::Running;
        hidden.workspace_id = Some("other".into());
        hidden.window_id = Some("other-window".into());
        app.registry.panes.push(hidden);
        app.registry.workspaces.push(Workspace {
            id: "other".into(),
            name: "Other".into(),
            revision: 42,
            windows: vec![Window {
                id: "other-window".into(),
                name: "Hidden terminal".into(),
                revision: 9,
                layout: Some(LayoutNode::Leaf {
                    pane_id: "hidden-pane".into(),
                }),
            }],
        });
        let before = serde_json::to_value(&app.registry).unwrap();
        assert!(
            app.rects(size())
                .iter()
                .all(|(pane, _)| pane != "hidden-pane")
        );
        // A stale sidebar workspace hint cannot transfer pane ownership.
        app.activate_sidebar(
            SidebarTarget::Pane {
                workspace: "history".into(),
                pane: "hidden-pane".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(app.state.workspace.as_deref(), Some("other"));
        assert_eq!(app.state.window.as_deref(), Some("other-window"));
        assert_eq!(app.state.focused.as_deref(), Some("hidden-pane"));
        assert_eq!(
            app.rects(size())
                .iter()
                .map(|(pane, _)| pane.as_str())
                .collect::<Vec<_>>(),
            vec!["hidden-pane"]
        );
        assert_eq!(serde_json::to_value(&app.registry).unwrap(), before);
        assert!(app.management.is_empty());
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn restoring_a_removed_projection_targets_only_the_panes_owning_window_revision() {
        use std::{os::unix::net::UnixListener, thread};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("restore.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let endpoint = Endpoint::unmanaged(&socket);
        let (mut app, _) = fixture();
        app.socket = endpoint.clone();
        unavailable_fixture(&mut app);
        let mut removed = app.registry.panes[0].clone();
        removed.id = "removed-pane".into();
        removed.status = PaneStatus::Running;
        removed.window_id = Some("owner-window".into());
        app.registry.panes.push(removed.clone());
        removed.id = "owner-neighbor".into();
        app.registry.panes.push(removed);
        app.registry.workspaces[0].windows.push(Window {
            id: "owner-window".into(),
            name: "Owner".into(),
            revision: 23,
            layout: Some(LayoutNode::Leaf {
                pane_id: "owner-neighbor".into(),
            }),
        });
        app.registry.workspaces[0].revision = 100;
        let before = serde_json::to_value(&app.registry).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let operation = read_resize_request(&mut stream);
            transport::test_wire::write_response(
                &mut stream,
                &Response {
                    version: PROTOCOL_VERSION,
                    failure: None,
                    ok: false,
                    result: None,
                    error: Some("fixture rejected layout".into()),
                },
            )
            .unwrap();
            operation
        });
        app.show_existing("removed-pane".into()).unwrap();
        assert_eq!(app.state.window.as_deref(), Some("owner-window"));
        let Operation::LayoutUpdate {
            workspace_id,
            window_id,
            expected_revision,
            layout,
        } = server.join().unwrap()
        else {
            panic!("restoration must be an owned layout update");
        };
        assert_eq!(
            (workspace_id.as_str(), window_id.as_str(), expected_revision),
            ("history", "owner-window", 23)
        );
        let mut projected = Vec::new();
        leaves(layout.as_ref(), &mut projected);
        assert_eq!(projected, vec!["owner-neighbor", "removed-pane"]);
        assert_eq!(serde_json::to_value(&app.registry).unwrap(), before);
        assert_eq!(app.management.len(), 1);
    }

    #[test]
    fn detach_reports_rejected_chat_writes_but_not_canceled_observations() {
        let (mut app, _) = fixture();
        let key = app.chat.track(chat::JobKind::EditorWrite(1));
        let receipt = jobs::Completion {
            key,
            result: Ok(Background::Chat(Box::new(Err(anyhow::anyhow!(
                "fixture rejected channel settings"
            ))))),
        };
        let error = finish_chat_write(&mut app.chat, receipt).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("fixture rejected channel settings")
        );

        let key = app.chat.track(chat::JobKind::EditorRead(1));
        let receipt = jobs::Completion {
            key,
            result: Ok(Background::Chat(Box::new(Err(anyhow::anyhow!(
                "fixture canceled channel observation"
            ))))),
        };
        finish_chat_write(&mut app.chat, receipt).unwrap();
    }

    fn submitted_form_operation(kind: FormKind, prepare: impl FnOnce(&mut App)) -> Operation {
        use std::{os::unix::net::UnixListener, thread};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("form.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let endpoint = Endpoint::unmanaged(&socket);
        let (mut app, _) = fixture();
        app.socket = endpoint.clone();
        unavailable_fixture(&mut app);
        app.open_form(kind, "renamed".into()).unwrap();
        prepare(&mut app);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_resize_request(&mut stream);
            transport::test_wire::write_response(
                &mut stream,
                &Response {
                    version: PROTOCOL_VERSION,
                    failure: None,
                    ok: false,
                    result: None,
                    error: Some("fixture revision rejection".into()),
                },
            )
            .unwrap();
            request
        });
        app.apply_form(size()).unwrap();
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        assert!(
            jobs.finish()
                .unwrap()
                .into_iter()
                .all(|completion| completion.result.is_err())
        );
        server.join().unwrap()
    }

    #[test]
    fn form_creation_is_atomic_preserves_native_cwd_and_captures_workspace_revision() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let cwd = PathBuf::from(OsString::from_vec(b"/native/\xffcwd".to_vec()));
        for window in [false, true] {
            let operation = submitted_form_operation(
                if window {
                    FormKind::CreateWindow
                } else {
                    FormKind::CreateWorkspace
                },
                |app| {
                    let form = app.state.form.as_mut().unwrap();
                    form.fields.primary.value.clear();
                    form.fields.inherit_directory(cwd.clone());
                    app.registry.workspaces[0].revision = 99;
                },
            );
            match operation {
                Operation::WorkspaceCreate {
                    name: None,
                    initial: Some(spec),
                } if !window => {
                    assert_eq!(spec.cwd, cwd);
                }
                Operation::WindowCreate {
                    workspace_id,
                    expected_revision: 7,
                    name: None,
                    spec,
                } if window => {
                    assert_eq!(workspace_id, "history");
                    assert_eq!(spec.cwd, cwd);
                }
                other => panic!("unexpected creation request: {other:?}"),
            }
        }
    }

    #[test]
    fn close_and_rename_forms_submit_owned_document_targets_with_captured_revisions() {
        for kind in [
            FormKind::CloseWorkspace,
            FormKind::CloseWindow,
            FormKind::RenameWindow,
        ] {
            let original = kind.clone();
            let operation = submitted_form_operation(kind, |app| {
                app.state.form.as_mut().unwrap().confirmed = true;
                app.registry.workspaces[0].revision = 90;
                app.registry.workspaces[0].windows[0].revision = 91;
            });
            match (original, operation) {
                (
                    FormKind::CloseWorkspace,
                    Operation::WorkspaceClose {
                        workspace_id,
                        expected_revision: 7,
                    },
                ) => {
                    assert_eq!(workspace_id, "history");
                }
                (
                    FormKind::CloseWindow,
                    Operation::WindowClose {
                        workspace_id,
                        window_id,
                        expected_revision: 7,
                    },
                )
                | (
                    FormKind::RenameWindow,
                    Operation::WindowRename {
                        workspace_id,
                        window_id,
                        expected_revision: 7,
                        ..
                    },
                ) => {
                    assert_eq!(workspace_id, "history");
                    assert_eq!(window_id, "history-window");
                }
                other => panic!("unexpected document mutation: {other:?}"),
            }
        }
    }

    #[test]
    fn shutdown_waits_for_policy_revocation_before_admitting_backend_detach() {
        use std::{os::unix::net::UnixListener, thread, time::Instant};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("retire.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let accept = || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "retirement worker did not connect");
                match bkpr_unix::readable(&listener, remaining) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    ready => assert!(ready.unwrap(), "retirement worker did not connect"),
                }
                return listener.accept().unwrap().0;
            }
        };
        let endpoint = Endpoint::unmanaged(&socket);
        let input = InputPump::new(&endpoint).unwrap();
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        let mut attached = app.views.remove("focused-pane").unwrap();
        let worker = thread::spawn(move || {
            let receipt = attached
                .retire(&input, "focused-pane", false, false, true)
                .unwrap()
                .unwrap();
            receipt.recv().unwrap().unwrap();
            input.finish().unwrap();
        });
        let mut policy = accept();
        assert!(matches!(read_resize_request(&mut policy), Operation::Pane {
            request: PaneRequest::Update { spec, .. }, ..
        } if !spec.visible && !spec.interactive && !spec.clipboard));
        assert!(
            !bkpr_unix::readable(&listener, Duration::from_millis(100)).unwrap(),
            "Detach overtook unacknowledged policy revocation"
        );
        transport::test_wire::write_response(
            &mut policy,
            &Response {
                version: PROTOCOL_VERSION,
                failure: None,
                ok: true,
                result: Some(serde_json::Value::Bool(true).into()),
                error: None,
            },
        )
        .unwrap();
        let mut detach = accept();
        assert!(matches!(read_resize_request(&mut detach), Operation::Pane {
            pane_id, request: PaneRequest::Detach { view_id },
        } if pane_id == "focused-pane" && view_id == "focused-view"));
        transport::test_wire::write_response(
            &mut detach,
            &Response {
                version: PROTOCOL_VERSION,
                failure: None,
                ok: true,
                result: Some(serde_json::Value::Bool(true).into()),
                error: None,
            },
        )
        .unwrap();
        worker.join().unwrap();
    }
    fn show_ci_popover(app: &mut App) -> Rect {
        app.registry.panes[0].workspace_id = Some("workspace".into());
        app.registry.panes[0].window_id = Some("window".into());
        app.registry.panes[0].project = Some(crate::ci::tests::project());
        app.registry.workspaces.push(Workspace {
            id: "workspace".into(),
            name: "Workspace".into(),
            revision: 1,
            windows: vec![Window {
                id: "window".into(),
                name: "Window".into(),
                revision: 1,
                layout: Some(LayoutNode::Leaf {
                    pane_id: "focused-pane".into(),
                }),
            }],
        });
        app.state.workspace = Some("workspace".into());
        app.state.window = Some("window".into());
        publish_test_tree(app);
        let target = TreeTarget {
            owner: app.tree_owner(),
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "focused-pane".into(),
            }),
        };
        let shared = Arc::clone(&app.tree);
        let rect = {
            let mut tree = shared.lock().unwrap();
            tree.hover(Some(&target));
            let rect = app
                .popover
                .paint_tree(&tree, Some(&target), 3..4, 24, size())
                .unwrap();
            assert!(app.popover.refresh_available(&tree));
            rect
        };
        app.synchronize_tree_focus();
        rect
    }

    #[test]
    fn passive_ci_hover_preserves_ordinary_pane_r_input_and_keyboard_focus() {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        show_ci_popover(&mut app);
        assert!(!app.state.sidebar.active);
        let focused = app.state.focused.clone();
        let views = app.views.len();
        let mut event = key("KeyR");
        event.text = "R".into();
        app.key(event, &mut Vec::new(), size(), &[]).unwrap();
        assert!(matches!(received.try_recv().unwrap(), Operation::Pane {
            pane_id, request: PaneRequest::Key { event, .. }
        } if pane_id == "focused-pane" && event.text == "R"));
        assert!(
            app.session_action.is_none(),
            "passive metadata cannot dispatch refresh"
        );
        assert_eq!(app.state.focused, focused);
        assert_eq!(app.views.len(), views);
    }

    #[test]
    fn popover_focus_loss_swallows_late_release_and_admits_next_press() {
        let size = size();
        let hits = Scene {
            size,
            surfaces: Vec::new(),
        }
        .hit_map();
        for late_release in [true, false] {
            let (mut app, _received) = fixture();
            attach_fixture(&mut app);
            show_ci_popover(&mut app);
            app.popover.scroll_by(i32::MAX);
            let rect = {
                let tree = app.tree.lock().unwrap();
                app.popover
                    .paint_tree(&tree, tree.hover.as_ref(), 3..4, 24, size)
                    .unwrap()
            };
            app.overlays.present(
                crate::popover::SURFACE_ID,
                OverlayPlacement::framed(rect, size),
                OverlayPolicy::PASSIVE,
                None,
            );
            let mut point = None;
            app.popover
                .paint_buttons(&Theme::default(), None, None, true, |_, button, _| {
                    point = Some((rect.x + button.x + 1, rect.y + button.y + 1));
                    false
                });
            let (x, y) = point.expect("painted CI refresh button");
            let mut parser = InputParser::new();
            let mut demux = ReplyDemux::default();
            let mut click = |app: &mut App, phase: char| {
                let packet = format!("\x1b[<0;{x};{y}{phase}");
                let mut events = decode_input(&mut parser, demux.feed(packet.as_bytes()), false);
                assert_eq!(events.len(), 1);
                let Some(ClientEvent::Mouse {
                    event,
                    button,
                    action,
                }) = events.pop()
                else {
                    panic!("expected a single physical mouse event");
                };
                app.mouse(event, Some((button, action)), size, &[], &[], &hits)
                    .unwrap();
            };
            click(&mut app, 'M');
            assert!(app.popover_button.is_some());
            assert!(app.session_action.is_none());
            app.host_focus_changed(false).unwrap();
            app.host_focus_changed(true).unwrap();
            if late_release {
                click(&mut app, 'm');
                assert!(app.button_pointer.is_none(), "old release reached overlay");
                assert!(app.session_action.is_none());
            }
            click(&mut app, 'M');
            assert!(app.popover_button.is_some(), "fresh press did not arm");
            click(&mut app, 'm');
            assert!(matches!(
                app.session_action,
                Some(SessionAction::CiRefresh { .. })
            ));
        }
    }
    #[test]
    fn unmanaged_launch_hint_renders_once_per_launch_and_stays_dismissed() {
        let (mut app, _) = fixture();
        let size = size();
        let pane = |birth: &str, pid: u32, durable_integration: bool| PaneInfo {
            id: "pane-hint".into(),
            workspace_id: None,
            window_id: None,
            title: "shell".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/work".into(),
            foreground_cwd: Some("/work".into()),
            harness: Some(HarnessInfo {
                kind: HarnessKind::Claude,
                pid,
                birth: birth.into(),
                cwd: "/work".into(),
                managed: None,
                launch_selector: None,
                durable_integration: Some(durable_integration),
                integration_resolved: true,
            }),
            harness_status: None,
            harness_status_changed_at_ms: None,
            project: None,
            home: "/work".into(),
            isolated_environment: false,
        };
        let publish = |app: &mut App, pane: PaneInfo, selected: bool| {
            app.registry.panes = vec![pane];
            app.registry.revision += 1;
            let registry = app.registry.clone();
            app.apply_registry_update(
                RegistryUpdate {
                    registry,
                    gui_selection: None,
                },
                selected,
            );
        };

        publish(&mut app, pane("birth-a", 41, false), false);
        paint_test_toasts(&mut app, size);
        assert!(app.toasts.lock().unwrap().is_empty());

        let expected = harness_hint::for_pane(&pane("birth-a", 41, false))
            .unwrap()
            .message();
        let compact = |text: &str| {
            text.chars()
                .filter(|c| c.is_ascii() && !c.is_whitespace() && !matches!(c, '[' | ']'))
                .collect::<String>()
        };

        publish(&mut app, pane("birth-a", 41, false), true);
        paint_test_toasts(&mut app, size);
        let (id, deadline, text, dismiss) = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().expect("launch hint");
            let text = card
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .map(|cell| cell.text.as_str())
                .collect::<String>();
            (card.id, toasts.next_deadline().unwrap(), text, card.dismiss)
        };
        // The separately painted dismiss button occupies its own columns and its glyph
        // interleaves with successive text rows when the card frame is flattened.
        let rendered = compact(&text).replace('x', "");
        assert_eq!(rendered, compact(&expected).replace('x', ""));
        assert!(dismiss.width > 0, "hint must be dismissible");

        // Metadata/status updates for the same launch never repeat the hint or renew its deadline.
        publish(&mut app, pane("birth-a", 41, false), true);
        {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            assert_eq!(toasts.next_deadline(), Some(deadline));
        }

        app.toasts.lock().unwrap().dismiss(id);
        publish(&mut app, pane("birth-a", 41, false), true);
        assert!(app.toasts.lock().unwrap().is_empty());

        // A new execution in the same pane gets one fresh hint; installed integrations omit install guidance.
        let expected_installed = harness_hint::for_pane(&pane("birth-b", 41, true))
            .unwrap()
            .message();
        publish(&mut app, pane("birth-b", 41, true), true);
        paint_test_toasts(&mut app, size);
        let text = {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            toasts
                .cards()
                .next()
                .unwrap()
                .surface
                .frame
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        };
        assert_eq!(
            compact(&text).replace('x', ""),
            compact(&expected_installed).replace('x', "")
        );
        assert!(!expected_installed.contains("bkpr install"));
    }

    #[test]
    fn launch_hints_wait_for_capacity_without_evicting_unseen_launches() {
        let (mut app, _) = fixture();
        let pointer = PointerFixture::new(&mut app);
        let kinds = [
            HarnessKind::Claude,
            HarnessKind::Codex,
            HarnessKind::Omp,
            HarnessKind::Pi,
        ];
        app.registry.panes = kinds
            .into_iter()
            .enumerate()
            .map(|(index, kind)| PaneInfo {
                id: format!("pane-hint-{index}"),
                workspace_id: None,
                window_id: None,
                title: "shell".into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: "/work".into(),
                foreground_cwd: Some("/work".into()),
                harness: Some(HarnessInfo {
                    kind,
                    pid: 100 + index as u32,
                    birth: format!("birth-{index}"),
                    cwd: "/work".into(),
                    managed: None,
                    launch_selector: None,
                    durable_integration: Some(true),
                    integration_resolved: true,
                }),
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: None,
                home: "/work".into(),
                isolated_environment: false,
            })
            .collect();
        app.registry.revision += 1;
        app.present_harness_hints(true);
        paint_test_toasts(&mut app, pointer.size);
        let (dismiss, deadline) = {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 3);
            let first = toasts.cards().next().unwrap();
            (first.dismiss, toasts.next_deadline().unwrap())
        };
        // Repeated status/registry observations neither evict pending launches nor renew deadlines.
        app.present_harness_hints(true);
        {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 3);
            assert_eq!(toasts.next_deadline(), Some(deadline));
        }
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, false);
        pointer.send(&mut app, 0, dismiss.x, dismiss.y, true);
        paint_test_toasts(&mut app, pointer.size);
        let texts = |app: &App| {
            app.toasts
                .lock()
                .unwrap()
                .cards()
                .map(|card| {
                    card.surface
                        .frame
                        .rows
                        .iter()
                        .flat_map(|row| &row.cells)
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let after = texts(&app);
        assert_eq!(after.len(), 3);
        assert!(after.iter().any(|text| text.contains("Pi")), "{after:?}");
        assert!(
            !after.iter().any(|text| text.contains("Claude")),
            "{after:?}"
        );
        // The dismissed live launch stays suppressed instead of re-entering the queue.
        app.present_harness_hints(true);
        assert_eq!(texts(&app).len(), 3);
        assert!(!texts(&app).iter().any(|text| text.contains("Claude")));
    }

    #[test]
    fn narrow_and_short_hints_use_minimal_wording_without_blocking() {
        for small in [
            Size {
                cols: 20,
                rows: 20,
                ..size()
            },
            Size {
                cols: 80,
                rows: 12,
                ..size()
            },
        ] {
            let (mut app, _) = fixture();
            app.registry.panes = [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::Omp]
                .into_iter()
                .enumerate()
                .map(|(index, kind)| {
                    hint_pane(
                        &format!("small-pane-{index}"),
                        kind,
                        200 + index as u32,
                        &format!("small-birth-{index}"),
                        Some(false),
                    )
                })
                .collect();
            app.registry.revision += 1;
            app.present_harness_hints(true);
            paint_test_toasts(&mut app, small);
            let texts = toast_texts(&app);
            assert_eq!(texts.len(), 3, "{small:?}: {texts:?}");
            assert!(
                app.hint_cards.iter().all(|card| card.presented),
                "{small:?}: minimal wording must complete every fitting card"
            );
            assert!(
                texts.iter().all(|text| text.contains("bkpr run ")),
                "{small:?}: {texts:?}"
            );
            if small.cols < 80 {
                assert!(
                    texts.iter().all(|text| !text.contains("install")),
                    "narrow hints use only minimal run wording: {texts:?}"
                );
            } else {
                let omp = texts
                    .iter()
                    .find(|text| text.contains("bkpr run omp"))
                    .expect("short viewport keeps the Omp hint");
                assert!(!omp.contains("install"), "{omp:?}");
            }
            // Re-presenting after visibility does not duplicate the now-visible launches.
            app.present_harness_hints(true);
            paint_test_toasts(&mut app, small);
            assert_eq!(app.toasts.lock().unwrap().cards().count(), 3);
        }
    }

    #[test]
    fn clipped_or_unpresented_hint_dismissal_persists() {
        let small = Size {
            cols: 5,
            rows: 24,
            ..size()
        };
        let (mut app, _) = fixture();
        app.registry.panes = vec![hint_pane(
            "clip-pane",
            HarnessKind::Claude,
            301,
            "clip-birth",
            Some(false),
        )];
        app.registry.revision += 1;
        app.present_harness_hints(true);
        paint_test_toasts(&mut app, small);
        assert_eq!(app.hint_cards.len(), 1);
        assert!(
            !app.hint_cards[0].presented,
            "clipped guidance is not marked presented"
        );
        let dismiss = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().expect("clipped hint card");
            card.dismiss
        };
        click_toast(&mut app, small, dismiss.x, dismiss.y, false);
        click_toast(&mut app, small, dismiss.x, dismiss.y, true);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.hint_cards.is_empty());
        app.registry.revision += 1;
        let registry = app.registry.clone();
        app.apply_registry_update(
            RegistryUpdate {
                registry,
                gui_selection: None,
            },
            true,
        );
        paint_test_toasts(&mut app, small);
        assert!(
            app.toasts.lock().unwrap().is_empty(),
            "dismissed clipped hint must not reappear after a registry update"
        );

        // A queued card dismissed before any presentation also stays dismissed.
        let (mut app, _) = fixture();
        app.registry.panes = vec![hint_pane(
            "queued-pane",
            HarnessKind::Claude,
            302,
            "queued-birth",
            Some(false),
        )];
        app.registry.revision += 1;
        app.present_harness_hints(true);
        assert_eq!(app.hint_cards.len(), 1);
        assert!(!app.hint_cards[0].presented);
        let id = app.hint_cards[0].id;
        app.toasts.lock().unwrap().dismiss(id);
        app.dismiss_harness_hint(id);
        app.present_harness_hints(true);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.hint_cards.is_empty());
    }

    #[test]
    fn stale_hints_withdraw_on_exit_replacement_and_binding_replacement() {
        let (mut app, _) = fixture();
        let normal = size();
        let publish = |app: &mut App, pane: PaneInfo| {
            app.registry.panes = vec![pane];
            app.registry.revision += 1;
            let registry = app.registry.clone();
            app.apply_registry_update(
                RegistryUpdate {
                    registry,
                    gui_selection: None,
                },
                true,
            );
        };
        let active = hint_pane(
            "stale-pane",
            HarnessKind::Claude,
            501,
            "birth-a",
            Some(true),
        );
        publish(&mut app, active.clone());
        paint_test_toasts(&mut app, normal);
        assert_eq!(app.toasts.lock().unwrap().cards().count(), 1);
        assert!(app.hint_cards[0].presented);

        // Exited launches never retain a visible hint.
        let mut exited = active.clone();
        exited.status = PaneStatus::Exited;
        publish(&mut app, exited);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.hint_cards.is_empty());

        // A replacement launch gets its own card and withdraws the old identity.
        let previous = hint_pane(
            "stale-pane-2",
            HarnessKind::Claude,
            502,
            "birth-prev",
            Some(true),
        );
        publish(&mut app, previous);
        paint_test_toasts(&mut app, normal);
        let old_id = app.toasts.lock().unwrap().cards().next().unwrap().id;
        let replacement = hint_pane(
            "stale-pane-2",
            HarnessKind::Claude,
            503,
            "birth-next",
            Some(true),
        );
        publish(&mut app, replacement.clone());
        paint_test_toasts(&mut app, normal);
        let new_id = {
            let toasts = app.toasts.lock().unwrap();
            let cards = toasts.cards().collect::<Vec<_>>();
            assert_eq!(cards.len(), 1);
            cards[0].id
        };
        assert_ne!(new_id, old_id);

        // Binding takeover withdraws unmanaged guidance for that launch.
        let mut bound = replacement;
        bound.harness.as_mut().unwrap().managed = Some(bkpr_protocol::ManagedHarness {
            launch_id: "launch".into(),
            conversation: None,
            error: None,
            first_prompt_submitted_at_ms: None,
            model: None,
        });
        publish(&mut app, bound);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.hint_cards.is_empty());

        // Queued clipped hints also disappear when their launch exits.
        let small = Size {
            cols: 5,
            rows: 24,
            ..size()
        };
        let queued = hint_pane("clip-pane", HarnessKind::Omp, 504, "birth-c", Some(false));
        publish(&mut app, queued.clone());
        paint_test_toasts(&mut app, small);
        assert_eq!(app.hint_cards.len(), 1);
        assert!(!app.hint_cards[0].presented);
        let mut exited_queued = queued;
        exited_queued.status = PaneStatus::Exited;
        publish(&mut app, exited_queued);
        assert!(app.toasts.lock().unwrap().is_empty());
        assert!(app.hint_cards.is_empty());
    }

    #[test]
    fn late_integration_result_refreshes_retained_hint_once() {
        let (mut app, _) = fixture();
        let normal = size();
        let publish = |app: &mut App, pane: PaneInfo| {
            app.registry.panes = vec![pane];
            app.registry.revision += 1;
            let registry = app.registry.clone();
            app.apply_registry_update(
                RegistryUpdate {
                    registry,
                    gui_selection: None,
                },
                true,
            );
        };
        publish(
            &mut app,
            hint_pane("late-pane", HarnessKind::Claude, 701, "late-birth", None),
        );
        paint_test_toasts(&mut app, normal);
        let (id, deadline) = {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            let card = toasts.cards().next().unwrap();
            (card.id, toasts.next_deadline().unwrap())
        };
        assert!(!toast_texts(&app)[0].contains("bkpr install"));

        publish(
            &mut app,
            hint_pane(
                "late-pane",
                HarnessKind::Claude,
                701,
                "late-birth",
                Some(false),
            ),
        );
        paint_test_toasts(&mut app, normal);
        {
            let toasts = app.toasts.lock().unwrap();
            assert_eq!(toasts.cards().count(), 1);
            let card = toasts.cards().next().unwrap();
            assert_eq!(card.id, id, "late verdict refreshes the retained card");
            assert_eq!(toasts.next_deadline(), Some(deadline));
        }
        assert!(
            toast_texts(&app)[0].contains("bkpr install claude"),
            "late missing-integration verdict updates guidance"
        );
        app.present_harness_hints(true);
        paint_test_toasts(&mut app, normal);
        assert_eq!(app.toasts.lock().unwrap().cards().count(), 1);

        let dismiss = {
            let toasts = app.toasts.lock().unwrap();
            toasts.cards().next().unwrap().dismiss
        };
        click_toast(&mut app, normal, dismiss.x, dismiss.y, false);
        click_toast(&mut app, normal, dismiss.x, dismiss.y, true);
        publish(
            &mut app,
            hint_pane(
                "late-pane",
                HarnessKind::Claude,
                701,
                "late-birth",
                Some(true),
            ),
        );
        paint_test_toasts(&mut app, normal);
        assert!(
            app.toasts.lock().unwrap().is_empty(),
            "late updates must not resurrect a dismissed launch"
        );
    }

    #[test]
    fn backgrounding_withdraws_unpresented_hint_cards() {
        let (mut app, _) = fixture();
        let small = Size {
            cols: 5,
            rows: 24,
            ..size()
        };
        app.registry.panes = [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::Omp]
            .into_iter()
            .enumerate()
            .map(|(index, kind)| {
                hint_pane(
                    &format!("withdraw-pane-{index}"),
                    kind,
                    300 + index as u32,
                    &format!("withdraw-birth-{index}"),
                    Some(false),
                )
            })
            .collect();
        app.registry.revision += 1;
        app.present_harness_hints(true);
        paint_test_toasts(&mut app, small);
        assert!(app.hint_cards.iter().any(|card| !card.presented));
        let before = app.toasts.lock().unwrap().cards().count();
        app.withdraw_pending_harness_hints();
        assert!(app.hint_cards.iter().all(|card| card.presented));
        assert!(app.toasts.lock().unwrap().cards().count() < before);
    }

    #[test]
    fn create_dialog_focuses_directory_and_completes_asynchronously_with_local_paths() {
        use std::fs;
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let sibling = root.path().join("projects");
        fs::create_dir_all(&sibling).unwrap();
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        app.record_recent_directory(project.clone());
        app.open_form(FormKind::CreateWorkspace, "workspace".into())
            .unwrap();
        let form = app.state.form.as_ref().unwrap();
        assert!(form.fields.directory_active());
        assert_eq!(
            form.fields.completion_status(),
            Some("Completing local directories…")
        );
        let local = app.modal_geometry(size()).1.size(size());
        assert_eq!(modal_form::completion_rect(form, local), None);
        assert!(app.path_completion.is_some());
        let wait_ready = |app: &mut App, status_prefix: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                app.poll_path_completion();
                if app.state.form.as_ref().is_some_and(|form| {
                    form.fields
                        .completion_status()
                        .is_some_and(|status| status.starts_with(status_prefix))
                }) {
                    return;
                }
                let fd = app.path_completion_fd().unwrap();
                bkpr_unix::readable(fd, Duration::from_millis(25)).unwrap();
                assert!(Instant::now() < deadline, "completion did not become ready");
            }
        };
        wait_ready(&mut app, "Recent directories");
        let local = app.modal_geometry(size()).1.size(size());
        let form = app.state.form.as_ref().unwrap();
        let rect = modal_form::completion_rect(form, local).expect("history list");
        assert!(rect.height >= 1);
        let list_size = Size {
            cols: rect.width,
            rows: rect.height,
            ..size()
        };
        let mut surface = UiSurface::new(list_size);
        app.state.form.as_mut().unwrap().fields.paint_completion(
            &mut surface,
            list_size,
            &Theme::default(),
        );
        let text: String = surface.frame.rows[0]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        let shown = text.trim_end();
        let candidate = format!("{}/", project.display());
        assert!(!shown.is_empty(), "{text:?}");
        if let Some(suffix) = shown.strip_prefix('…') {
            assert!(
                candidate.ends_with(suffix),
                "painted suffix {shown:?} must match the end of {candidate:?}"
            );
        } else {
            assert!(
                candidate.starts_with(shown),
                "painted prefix {shown:?} must match the start of {candidate:?}"
            );
        }

        let typed = project.clone();
        {
            let form = app.state.form.as_mut().unwrap();
            form.fields.directory = TextInput::new(
                typed.to_string_lossy().into_owned(),
                crate::TEXT_INPUT_LIMIT,
            );
        }
        app.schedule_path_completion().unwrap();
        assert_eq!(
            app.state.form.as_ref().unwrap().fields.completion_status(),
            Some("Completing local directories…")
        );
        wait_ready(&mut app, "Matching directories");
        app.key(key("ArrowRight"), &mut Vec::new(), size(), &[])
            .unwrap();
        let form = app.state.form.as_ref().unwrap();
        assert_eq!(form.fields.directory.value, format!("{}/", typed.display()));
        assert_eq!(form.fields.primary.value, "workspace");
    }

    fn wait_for_completion_status(app: &mut App, prefix: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            app.poll_path_completion();
            if app.state.form.as_ref().is_some_and(|form| {
                form.fields
                    .completion_status()
                    .is_some_and(|status| status.starts_with(prefix))
            }) {
                return;
            }
            let fd = app.path_completion_fd().unwrap();
            bkpr_unix::readable(fd, Duration::from_millis(25)).unwrap();
            assert!(
                Instant::now() < deadline,
                "completion did not become {prefix}"
            );
        }
    }

    #[test]
    fn completion_response_preserves_submission_errors() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("alpha")).unwrap();
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        app.open_form(FormKind::CreateWorkspace, String::new())
            .unwrap();
        {
            let form = app.state.form.as_mut().unwrap();
            form.fields.directory = TextInput::new(
                root.path().join("al").to_string_lossy().into_owned(),
                crate::TEXT_INPUT_LIMIT,
            );
        }
        app.schedule_path_completion().unwrap();
        app.state.form.as_mut().unwrap().error = Some("Couldn't complete this action.".into());
        wait_for_completion_status(&mut app, "Matching directories");
        assert_eq!(
            app.state.form.as_ref().unwrap().error.as_deref(),
            Some("Couldn't complete this action.")
        );
    }

    #[test]
    fn completion_hidden_by_error_requires_a_visible_slot_before_right_accepts() {
        use crate::path_completion::{Candidate, Response};
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        app.open_form(FormKind::CreateWorkspace, String::new())
            .unwrap();
        {
            let form = app.state.form.as_mut().unwrap();
            form.fields.directory = TextInput::new("/tmp/al".into(), crate::TEXT_INPUT_LIMIT);
            form.fields.directory.cursor = form.fields.directory.value.len();
            form.fields.begin_completion(9, "/tmp/al".into());
            assert!(form.fields.apply_completion(Response {
                serial: 9,
                query: "/tmp/al".into(),
                candidates: vec![Candidate {
                    text: "/tmp/alpha/".into(),
                }],
                truncated: false,
            }));
            form.error = Some("Couldn't complete this action.".into());
        }
        let mut boundary = None;
        for rows in 5..30 {
            let screen = Size {
                cols: 80,
                rows,
                ..size()
            };
            app.state.form.as_mut().unwrap().error = Some("Couldn't complete this action.".into());
            let local_with = app.modal_geometry(screen).1.size(screen);
            let hidden = {
                let form = app.state.form.as_ref().unwrap();
                modal_form::completion_rect(form, local_with).is_none()
            };
            if !hidden {
                continue;
            }
            app.state.form.as_mut().unwrap().error = None;
            let local_without = app.modal_geometry(screen).1.size(screen);
            let clean_visible = {
                let form = app.state.form.as_ref().unwrap();
                modal_form::completion_rect(form, local_without).is_some()
            };
            app.state.form.as_mut().unwrap().error = Some("Couldn't complete this action.".into());
            if clean_visible {
                boundary = Some(screen);
                break;
            }
        }
        let screen = boundary.expect("a height where the error hides the suggestion row");
        app.key(key("ArrowRight"), &mut Vec::new(), screen, &[])
            .unwrap();
        let form = app.state.form.as_ref().unwrap();
        assert_eq!(form.fields.directory.value, "/tmp/al");
        assert!(form.error.is_none());

        app.key(key("ArrowRight"), &mut Vec::new(), screen, &[])
            .unwrap();
        assert_eq!(
            app.state.form.as_ref().unwrap().fields.directory.value,
            "/tmp/alpha/"
        );
    }

    #[test]
    fn shrink_hiding_completion_prevents_enter_from_accepting_it() {
        use crate::path_completion::{Candidate, Response};
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        app.open_form(FormKind::CreateWorkspace, String::new())
            .unwrap();
        {
            let form = app.state.form.as_mut().unwrap();
            form.fields.directory = TextInput::new("/tmp/al".into(), crate::TEXT_INPUT_LIMIT);
            form.fields.directory.cursor = form.fields.directory.value.len();
            form.fields.begin_completion(9, "/tmp/al".into());
            assert!(form.fields.apply_completion(Response {
                serial: 9,
                query: "/tmp/al".into(),
                candidates: vec![Candidate {
                    text: "/tmp/alpha/".into(),
                }],
                truncated: false,
            }));
        }
        let visible = size();
        let local = app.modal_geometry(visible).1.size(visible);
        assert!(modal_form::completion_rect(app.state.form.as_ref().unwrap(), local).is_some());
        app.key(key("ArrowDown"), &mut Vec::new(), visible, &[])
            .unwrap();
        assert_eq!(
            app.state.form.as_ref().unwrap().fields.directory.value,
            "/tmp/al"
        );

        let hidden = (5..30)
            .map(|rows| Size {
                cols: 80,
                rows,
                ..size()
            })
            .find(|screen| {
                let local = app.modal_geometry(*screen).1.size(*screen);
                modal_form::completion_rect(app.state.form.as_ref().unwrap(), local).is_none()
            })
            .expect("a height where the completion list is hidden");
        app.key(key("Enter"), &mut Vec::new(), hidden, &[]).unwrap();
        assert_eq!(
            app.state.form.as_ref().unwrap().fields.directory.value,
            "/tmp/al"
        );
    }

    #[test]
    fn app_page_navigation_uses_the_painted_list_height() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..20 {
            std::fs::create_dir_all(root.path().join(format!("d{index:02}"))).unwrap();
        }
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        app.open_form(FormKind::CreateWorkspace, String::new())
            .unwrap();
        {
            let form = app.state.form.as_mut().unwrap();
            form.fields.directory = TextInput::new(
                format!("{}/", root.path().display()),
                crate::TEXT_INPUT_LIMIT,
            );
        }
        app.schedule_path_completion().unwrap();
        wait_for_completion_status(&mut app, "Matching directories");
        let local = app.modal_geometry(size()).1.size(size());
        let list_height = modal_form::completion_rect(app.state.form.as_ref().unwrap(), local)
            .expect("matching list")
            .height as usize;
        assert!(list_height > 1 && list_height < 20);
        app.key(key("PageDown"), &mut Vec::new(), size(), &[])
            .unwrap();
        app.key(key("ArrowRight"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert_eq!(
            app.state.form.as_ref().unwrap().fields.directory.value,
            format!("{}/d{list_height:02}/", root.path().display())
        );
    }

    #[test]
    fn successful_creation_records_bounded_session_recent_directories() {
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        let first = PathBuf::from("/tmp/recent-one");
        let snapshot = app.registry.clone();
        for index in 0..=RECENT_DIRECTORY_LIMIT {
            let directory = if index == 0 {
                first.clone()
            } else {
                PathBuf::from(format!("/tmp/recent-{index}"))
            };
            app.accept_management(
                management::Completion {
                    registry: snapshot.clone(),
                    selection: None,
                },
                Some(ManagementIntent {
                    epoch: app.selection_epoch,
                    selection: None,
                    created_directory: Some(directory),
                    closing_in: None,
                    jump: None,
                }),
            );
        }
        assert_eq!(app.recent_directories.len(), RECENT_DIRECTORY_LIMIT);
        assert!(!app.recent_directories.contains(&first));
        app.accept_management(
            management::Completion {
                registry: snapshot,
                selection: None,
            },
            Some(ManagementIntent {
                epoch: app.selection_epoch,
                selection: None,
                created_directory: Some(PathBuf::from("/tmp/recent-3")),
                closing_in: None,
                jump: None,
            }),
        );
        assert_eq!(app.recent_directories.len(), RECENT_DIRECTORY_LIMIT);
        assert_eq!(app.recent_directories[0], PathBuf::from("/tmp/recent-3"));
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CapturedPaneUpdate {
        pane: String,
        size: Size,
        kind: &'static str,
        visible: bool,
        interactive: bool,
        clipboard: bool,
        input: bool,
    }

    fn captured_pane_updates(capture: &updates::Capture) -> Vec<CapturedPaneUpdate> {
        let mut updates = Vec::new();
        while let Ok(operation) = capture.try_recv() {
            let Operation::Pane {
                pane_id, request, ..
            } = operation
            else {
                panic!("unexpected non-pane operation");
            };
            let (kind, spec) = match request {
                PaneRequest::Update { spec, .. } => ("update", spec),
                PaneRequest::Activate { spec, .. } => ("activate", spec),
                PaneRequest::Focus { .. } => continue,
                _ => panic!("unexpected pane request"),
            };
            updates.push(CapturedPaneUpdate {
                pane: pane_id,
                size: spec.size,
                kind,
                visible: spec.visible,
                interactive: spec.interactive,
                clipboard: spec.clipboard,
                input: spec.input,
            });
        }
        updates
    }

    fn pane_update(
        pane: &str,
        size: Size,
        kind: &'static str,
        visible: bool,
        interactive: bool,
        clipboard: bool,
    ) -> CapturedPaneUpdate {
        CapturedPaneUpdate {
            pane: pane.into(),
            size,
            kind,
            visible,
            interactive,
            clipboard,
            input: true,
        }
    }

    fn pending_clipboard(request_id: &str, view_id: &str) -> ClipboardPending {
        ClipboardPending {
            request_id: request_id.into(),
            view_id: view_id.into(),
            request: ClipboardRequest {
                operation: ClipboardOperation::Write {
                    contents: vec![ClipboardContent {
                        mime: "text/plain".into(),
                        data: b"clipboard".to_vec(),
                    }],
                },
                location: ClipboardLocation::Standard,
                name: String::new(),
                granted: true,
                can_remember: false,
                paste_offer_id: None,
            },
        }
    }

    fn snapshot_for_view(
        view: &Attached,
        spec: ViewSpec,
        clipboard: Option<ClipboardPending>,
    ) -> updates::Snapshot {
        let mut metadata = view.metadata.clone();
        metadata.snapshot_revision = metadata.snapshot_revision.wrapping_add(1);
        metadata.views = vec![ViewInfo {
            id: view.view.clone(),
            spec,
            activity: 1,
            scrollback_offset: 0,
        }];
        metadata.clipboard_pending = clipboard.is_some();
        metadata.clipboard = clipboard;
        updates::Snapshot {
            metadata,
            scene: None,
            transports: Vec::new(),
            sequence: 1,
            held_as_of: 0,
        }
    }

    fn apply_view_snapshot(
        app: &mut App,
        pane: &str,
        spec: ViewSpec,
        clipboard: Option<ClipboardPending>,
    ) {
        let snapshot = snapshot_for_view(&app.views[pane], spec, clipboard);
        app.views
            .get_mut(pane)
            .unwrap()
            .apply_snapshot(snapshot)
            .unwrap();
    }

    #[test]
    fn pane_zoom_fences_clipboard_and_metadata_until_restoration_confirmed() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let original = app.views["beta"].spec.clone();
        let view_id = app.views["beta"].view.clone();

        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        assert_eq!(app.views["beta"].restore, RestorePhase::Suspended);
        assert!(app.views["beta"].live_metadata().is_none());
        assert!(app.views["beta"].metadata.clipboard.is_none());

        app.toggle_zoom().unwrap();
        let unzoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        assert_eq!(app.views["beta"].restore, RestorePhase::CheckpointPending);
        let step = app.views["beta"].spec.clone();
        assert!(step.visible && !step.interactive && !step.clipboard);

        let stale = snapshot_for_view(
            &app.views["beta"],
            original,
            Some(pending_clipboard("stale", &view_id)),
        );
        app.views
            .get_mut("beta")
            .unwrap()
            .apply_snapshot(stale)
            .unwrap();
        assert_eq!(app.views["beta"].restore, RestorePhase::CheckpointPending);
        assert!(app.views["beta"].metadata.clipboard.is_none());
        assert!(app.views["beta"].clipboard_id.is_none());
        assert!(app.views["beta"].live_metadata().is_none());

        let checkpoint = snapshot_for_view(
            &app.views["beta"],
            step,
            Some(pending_clipboard("checkpoint", &view_id)),
        );
        app.views
            .get_mut("beta")
            .unwrap()
            .apply_snapshot(checkpoint)
            .unwrap();
        assert_eq!(app.views["beta"].restore, RestorePhase::CheckpointObserved);
        assert!(app.views["beta"].metadata.clipboard.is_none());
        assert!(app.views["beta"].live_metadata().is_none());

        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        assert_eq!(app.views["beta"].restore, RestorePhase::FinalPending);
        let final_spec = app.views["beta"].spec.clone();
        assert!(final_spec.visible && final_spec.interactive && final_spec.clipboard);
        let fresh = snapshot_for_view(
            &app.views["beta"],
            final_spec,
            Some(pending_clipboard("fresh", &view_id)),
        );
        app.views
            .get_mut("beta")
            .unwrap()
            .apply_snapshot(fresh)
            .unwrap();
        assert_eq!(app.views["beta"].restore, RestorePhase::Active);
        assert!(app.views["beta"].live_metadata().is_some());
        assert_eq!(
            app.views["beta"]
                .metadata
                .clipboard
                .as_ref()
                .unwrap()
                .request_id,
            "fresh"
        );
    }

    #[test]
    fn pane_zoom_unfocused_restoration_does_not_claim_sizing() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}

        app.toggle_zoom().unwrap();
        let unzoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &unzoomed, false)
            .unwrap();
        let first = captured_pane_updates(&capture);
        assert!(
            first.iter().all(|update| update.kind == "update"),
            "{first:?}"
        );
        assert_eq!(app.views["beta"].restore, RestorePhase::CheckpointPending);
        let step = app.views["beta"].spec.clone();
        apply_view_snapshot(&mut app, "beta", step, None);
        app.sync_views(pointer.size, &layout, &unzoomed, false)
            .unwrap();
        let second = captured_pane_updates(&capture);
        assert!(
            second.iter().all(|update| update.kind == "update"),
            "{second:?}"
        );
        assert!(second.iter().all(|update| update.kind != "activate"));
        assert!(second.iter().any(|update| {
            update.pane == "beta" && update.visible && update.interactive && update.clipboard
        }));
    }

    #[test]
    fn pane_zoom_restores_focus_in_after_activation_is_confirmed() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}

        app.focus("beta".into());
        let unzoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        app.notify_focus().unwrap();
        while capture.try_recv().is_ok() {}
        let step = app.views["beta"].spec.clone();
        apply_view_snapshot(&mut app, "beta", step, None);
        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        assert_eq!(app.views["beta"].restore, RestorePhase::FinalPending);
        app.notify_focus().unwrap();
        assert!(!matches!(
            capture.try_recv(),
            Ok(Operation::Pane {
                request: PaneRequest::Focus { focused: true, .. },
                ..
            })
        ));
        let final_spec = app.views["beta"].spec.clone();
        apply_view_snapshot(&mut app, "beta", final_spec, None);
        assert_eq!(app.views["beta"].restore, RestorePhase::Active);
        app.notify_focus().unwrap();
        let mut focused = false;
        while let Ok(operation) = capture.try_recv() {
            if let Operation::Pane {
                pane_id,
                request:
                    PaneRequest::Focus {
                        view_id,
                        focused: true,
                    },
            } = operation
            {
                focused |= pane_id == "beta" && view_id == "beta-view";
            }
        }
        assert!(focused, "focus-in must follow confirmed activation");
    }

    #[test]
    fn pane_zoom_suspension_cancels_inflight_enhanced_paste() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let mut paste = consent(true);
        paste.pane = "beta".into();
        paste.view = "beta-view".into();
        app.consent = Some(paste);
        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        assert!(app.consent.is_none());
        assert_eq!(app.views["beta"].restore, RestorePhase::Suspended);
        while let Ok(operation) = capture.try_recv() {
            assert!(!matches!(
                operation,
                Operation::Pane {
                    request: PaneRequest::PasteContents { .. },
                    ..
                }
            ));
        }

        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        app.paste_reply(b"5522;type=read:status=OK:pw=cHc=;")
            .unwrap();
        assert!(app.paste_offer.is_some());
        app.focus("beta".into());
        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        assert!(app.paste_offer.is_none());
        assert!(app.paste_target.is_none());
        assert_eq!(app.views["focused-pane"].restore, RestorePhase::Suspended);
    }

    #[test]
    fn dense_grid_zoom_prioritizes_focused_update_and_defers_policy_backpressure() {
        let (mut app, capture) = fixture();
        for index in 0..9 {
            let pane = format!("grid-{index}");
            let view = format!("grid-view-{index}");
            attach_named_fixture(&mut app, &pane, &view);
            app.registry.panes.last_mut().unwrap().workspace_id = Some("grid".into());
            app.registry.panes.last_mut().unwrap().window_id = Some("grid-window".into());
        }
        app.state.focused = Some("grid-0".into());
        app.notified_focus = None;
        app.focus_intent = None;
        app.lease_pending.clear();
        let size = size();
        let layout: Vec<(String, Rect)> = (0..9)
            .map(|index| {
                (
                    format!("grid-{index}"),
                    Rect {
                        x: index as u16 * 3,
                        y: 0,
                        width: 10,
                        height: 8,
                    },
                )
            })
            .collect();
        let full = app.screen_geometry(size).1;
        let presented = vec![("grid-0".to_string(), full)];
        app.sync_views(size, &layout, &presented, true).unwrap();
        assert!(app.input_failures.is_empty());
        assert!(app.latest_diagnostic().is_none());
        let first = captured_pane_updates(&capture);
        assert_eq!(first.len(), 8);
        assert_eq!(first.first().unwrap().pane, "grid-0");
        assert_eq!(
            first
                .iter()
                .filter(|update| update.pane == "grid-0")
                .count(),
            1
        );

        app.sync_views(size, &layout, &presented, true).unwrap();
        assert!(app.input_failures.is_empty());
        assert!(app.latest_diagnostic().is_none());
        let second = captured_pane_updates(&capture);
        assert_eq!(second.len(), 1);
        assert!(!first.iter().any(|update| update.pane == second[0].pane));
        assert!(second[0].pane.starts_with("grid-"));
        assert!(!second[0].visible && !second[0].interactive && !second[0].clipboard);
    }

    #[test]
    fn unavailable_session_does_not_advertise_zoom() {
        let (mut app, _) = fixture();
        resize_fixture(&mut app);
        app.socket = Endpoint::unavailable();
        app.spawn_defaults = None;
        assert!(!app.supports_action(crate::keyguide::Action::ToggleZoom));
        assert!(!app.supports_action(crate::keyguide::Action::ExitZoom));

        let (mut app, _) = fixture();
        resize_fixture(&mut app);
        app.toggle_zoom().unwrap();
        app.socket = Endpoint::unavailable();
        app.spawn_defaults = None;
        assert!(app.supports_action(crate::keyguide::Action::ToggleZoom));
        assert!(app.supports_action(crate::keyguide::Action::ExitZoom));
        app.toggle_zoom().unwrap();
        assert!(!app.state.zoomed());
    }

    #[test]
    fn collapsed_zoom_feedback_resolves_from_presented_rects() {
        let (mut app, _capture) = fixture();
        attach_fixture(&mut app);
        attach_named_fixture(&mut app, "beta", "beta-view");
        app.registry.workspaces = vec![Workspace {
            id: "resize".into(),
            name: "resize".into(),
            revision: 1,
            windows: vec![Window {
                id: "resize-window".into(),
                name: "Resize".into(),
                revision: 1,
                layout: Some(LayoutNode::Split {
                    axis: Axis::Vertical,
                    ratio: 500,
                    first: Box::new(LayoutNode::Leaf {
                        pane_id: "focused-pane".into(),
                    }),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: "beta".into(),
                    }),
                }),
            }],
        }];
        for pane in &mut app.registry.panes {
            pane.workspace_id = Some("resize".into());
            pane.window_id = Some("resize-window".into());
        }
        app.state = Controller::new(&app.registry);
        app.state.focus("beta".into());
        app.toggle_zoom().unwrap();
        let tiny = Size {
            cols: 30,
            rows: 4,
            ..size()
        };
        let layout = app.layout_rects(tiny);
        let presented = app.rects(tiny);
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].0, "focused-pane");
        assert_eq!(presented[0].0, "beta");
        app.sync_views(tiny, &layout, &presented, true).unwrap();
        let viewport = app.pane_content(presented[0].1).size(tiny);
        app.begin_pane_attach("beta", viewport);
        assert!(app.pane_feedback.contains_key("beta"));
        app.sync_pane_feedback(tiny, &presented);
        assert!(
            !app.pane_feedback.contains_key("beta"),
            "a presented frame must resolve its loading feedback"
        );
    }

    #[test]
    fn escape_exits_zoom_only_when_zoomed_and_preserves_escape_elsewhere() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        assert!(!app.state.zoomed());
        app.key(key("Escape"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                pane_id,
                request: PaneRequest::Key { event, .. },
                ..
            } if pane_id == "focused-pane"
                && event.key == "Escape"
                && event.action == KeyAction::Press
        ));

        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let original = app.views["focused-pane"].spec.size;
        let peer = app.views["beta"].spec.size;
        app.toggle_zoom().unwrap();
        assert!(app.state.zoomed());
        assert!(app.supports_action(crate::keyguide::Action::ExitZoom));
        assert_eq!(app.guide_context(), crate::keyguide::Context::Zoomed);
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let escape = key("Escape");
        app.key(
            escape.clone(),
            &mut Vec::new(),
            pointer.size,
            &pointer.rects,
        )
        .unwrap();
        assert!(!app.state.zoomed());
        assert!(!app.supports_action(crate::keyguide::Action::ExitZoom));
        assert_eq!(app.guide_context(), crate::keyguide::Context::Application);
        assert_eq!(app.rects(pointer.size), layout);
        assert!(
            capture.try_recv().is_err(),
            "Esc exit zoom must not reach the pane"
        );
        let mut release = escape;
        release.action = KeyAction::Release;
        app.key(release, &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(
            capture.try_recv().is_err(),
            "suppressed Esc release must not reach the pane"
        );
        let unzoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        assert_eq!(
            captured_pane_updates(&capture),
            vec![
                pane_update("focused-pane", original, "activate", true, true, true),
                pane_update("beta", peer, "update", true, false, false),
            ]
        );

        let (mut app, _) = fixture();
        let pointer = resize_fixture(&mut app);
        app.toggle_zoom().unwrap();
        app.begin_theme_picker();
        assert_eq!(app.guide_context(), crate::keyguide::Context::Theme);
        app.key(key("Escape"), &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(app.theme_picker.is_none());
        assert!(
            app.state.zoomed(),
            "Esc in a modal must not exit zoom underneath"
        );
    }

    #[test]
    fn pane_zoom_hints_appear_in_normal_and_zoomed_modes() {
        use crate::keyguide::Context;
        let (mut app, _) = fixture();
        let pointer = resize_fixture(&mut app);
        app.state.sidebar.active = false;
        app.refresh_guide(pointer.size);
        assert_eq!(app.guide_context(), Context::Application);
        let normal_rows = app.guide.content.expanded.len();
        let normal = app.guide.content.expanded.join("\n");
        assert!(
            normal.contains("Ctrl-b z") && normal.contains("zoom pane"),
            "{normal}"
        );
        assert!(!normal.contains("exit zoom"), "{normal}");
        let normal_geometry = app.guide_geometry(pointer.size).unwrap();

        app.toggle_zoom().unwrap();
        app.refresh_guide(pointer.size);
        assert_eq!(app.guide_context(), Context::Zoomed);
        let zoomed_rows = app.guide.content.expanded.len();
        let zoomed = app.guide.content.expanded.join("\n");
        assert!(
            zoomed.contains("Esc") && zoomed.contains("exit zoom"),
            "{zoomed}"
        );
        assert!(
            zoomed.contains("Ctrl-b z") && zoomed.contains("zoom pane"),
            "{zoomed}"
        );
        assert!(
            zoomed_rows > normal_rows,
            "zoomed hints should add the Esc row: normal={normal_rows} zoomed={zoomed_rows}"
        );
        let zoomed_geometry = app.guide_geometry(pointer.size).unwrap();
        assert!(
            zoomed_geometry.height > normal_geometry.height,
            "guide height should grow with the Esc hint"
        );
        let sidebar = app.screen_geometry(pointer.size).0;
        assert!(
            crate::controller::sidebar_content_rows(sidebar, app.guide_rows(pointer.size)) > 0,
            "hint rows must leave usable sidebar content capacity"
        );

        app.toggle_zoom().unwrap();
        app.refresh_guide(pointer.size);
        assert_eq!(app.guide_context(), Context::Application);
        assert_eq!(app.guide.content.expanded.len(), normal_rows);
        assert!(
            !app.guide
                .content
                .expanded
                .iter()
                .any(|row| row.contains("exit zoom"))
        );
    }

    #[test]
    fn pane_zoom_projects_full_window_and_revokes_hidden_sibling_authority() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let area = app.screen_geometry(pointer.size).1;
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let original = app.views["focused-pane"].spec.size;
        let peer = app.views["beta"].spec.size;
        let registry_before = serde_json::to_value(&app.registry).unwrap();

        app.toggle_zoom().unwrap();
        assert_eq!(app.state.zoom_pane(), Some("focused-pane"));
        assert_eq!(
            serde_json::to_value(&app.registry).unwrap(),
            registry_before
        );
        let zoomed = app.rects(pointer.size);
        assert_eq!(zoomed, vec![("focused-pane".into(), area)]);
        assert_eq!(app.layout_rects(pointer.size), layout);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        let full = app.pane_content(area).size(pointer.size);
        assert_ne!(full, original);
        assert_eq!(
            captured_pane_updates(&capture),
            vec![
                pane_update("focused-pane", full, "activate", true, true, true),
                pane_update("beta", peer, "update", false, false, false),
            ]
        );
        assert_eq!(app.views["beta"].spec.size, peer);
        assert!(!app.views["beta"].spec.visible);
        assert!(!app.views["beta"].spec.interactive);
        assert!(!app.views["beta"].spec.clipboard);
        assert!(app.views["beta"].spec.input);
        assert!(app.retiring.is_empty());
        assert!(app.resize_feedback(pointer.size).is_empty());
        assert!(app.begin_keyboard_resize(pointer.size).is_err());

        app.toggle_zoom().unwrap();
        assert_eq!(app.state.zoom_pane(), None);
        let unzoomed = app.rects(pointer.size);
        assert_eq!(unzoomed, layout);
        app.sync_views(pointer.size, &layout, &unzoomed, true)
            .unwrap();
        assert_eq!(
            captured_pane_updates(&capture),
            vec![
                pane_update("focused-pane", original, "activate", true, true, true),
                pane_update("beta", peer, "update", true, false, false),
            ]
        );
        assert_eq!(app.views["beta"].spec.size, peer);
        assert!(app.views["beta"].spec.visible);
        assert!(app.views.contains_key("beta"));
        assert!(app.retiring.is_empty());
    }

    #[test]
    fn zoom_action_is_advertised_in_keyguide_and_pane_context_menu() {
        use crate::keyguide::{Action, Context};
        let (mut app, _capture) = fixture();
        let pointer = resize_fixture(&mut app);
        assert!(app.supports_action(Action::ToggleZoom));
        let mut z = key("KeyZ");
        z.text = "z".into();
        assert_eq!(
            crate::keyguide::lookup(Context::CommandPrefix, &z),
            Some(Action::ToggleZoom)
        );
        app.state.prefix = true;
        app.refresh_guide(pointer.size);
        assert!(
            app.guide
                .content
                .expanded
                .iter()
                .any(|row| row.contains("toggle pane zoom")),
            "keyguide rows: {:?}",
            app.guide.content.expanded
        );
        app.key(z, &mut Vec::new(), pointer.size, &pointer.rects)
            .unwrap();
        assert!(app.state.zoomed());
        app.toggle_zoom().unwrap();
        assert!(!app.state.zoomed());

        publish_test_tree(&mut app);
        let target = TreeTarget {
            owner: app.tree_owner(),
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "resize".into(),
                pane: "focused-pane".into(),
            }),
        };
        let menu_text = |app: &mut App| {
            app.open_sidebar_menu(Some(target.clone()), (0, 0), pointer.size);
            let menu = app.sidebar_menu.as_mut().expect("pane context menu");
            let placement = menu.widget.placement(pointer.size).expect("menu fits");
            menu.widget.paint(
                placement.outer.size(pointer.size),
                &Theme::default(),
                bkpr_tui_framework::window::PopupRim::Outline,
            );
            menu.widget
                .frame()
                .expect("painted menu")
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let dispatch = |app: &mut App| {
            let menu = app.sidebar_menu.as_mut().expect("open pane menu");
            let mut found = false;
            for _ in 0..32 {
                if menu.widget.selected() == Some(&Action::ToggleZoom) {
                    found = true;
                    break;
                }
                menu.widget.navigate(true);
            }
            assert!(found, "zoom action missing from the rendered pane menu");
            app.choose_sidebar_menu(Action::ToggleZoom, pointer.size);
            let Some(SessionAction::Tree {
                target,
                action,
                size,
                preserve_hover,
            }) = app.session_action.take()
            else {
                panic!("expected sidebar tree action");
            };
            let TreeNode::Native(native) = target.node else {
                panic!("expected native pane target");
            };
            app.dispatch_tree_action(Some(&native), action, size, preserve_hover)
                .unwrap();
        };
        assert!(menu_text(&mut app).contains("Zoom pane"));
        dispatch(&mut app);
        assert!(app.state.zoomed());
        assert!(menu_text(&mut app).contains("Unzoom pane"));
        dispatch(&mut app);
        assert!(!app.state.zoomed());
        show_chat(&mut app, "resize");
        assert!(app.chat_active());
        assert!(menu_text(&mut app).contains("Zoom pane"));
        dispatch(&mut app);
        assert!(app.state.zoomed());
        assert!(!app.chat.visible());
    }

    #[test]
    fn pane_menu_zoom_targets_unfocused_sibling_through_focus_lease() {
        use crate::keyguide::Action;
        let (mut app, _capture) = fixture();
        let pointer = resize_fixture(&mut app);
        publish_test_tree(&mut app);
        let target = TreeTarget {
            owner: app.tree_owner(),
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "resize".into(),
                pane: "beta".into(),
            }),
        };
        app.open_sidebar_menu(Some(target), (0, 0), pointer.size);
        let menu = app.sidebar_menu.as_mut().expect("pane context menu");
        let mut found = false;
        for _ in 0..32 {
            if menu.widget.selected() == Some(&Action::ToggleZoom) {
                found = true;
                break;
            }
            menu.widget.navigate(true);
        }
        assert!(found);
        app.choose_sidebar_menu(Action::ToggleZoom, pointer.size);
        let Some(SessionAction::Tree {
            target,
            action,
            size,
            preserve_hover,
        }) = app.session_action.take()
        else {
            panic!("expected sidebar tree action");
        };
        let TreeNode::Native(native) = target.node else {
            panic!("expected native pane target");
        };
        app.dispatch_tree_action(Some(&native), action, size, preserve_hover)
            .unwrap();
        assert_eq!(app.state.focused.as_deref(), Some("beta"));
        assert_eq!(app.state.zoom_pane(), Some("beta"));
        assert!(app.lease_pending.contains("beta"));
        assert!(
            app.focus_intent
                .as_ref()
                .is_some_and(|intent| intent.pane == "beta")
        );
    }

    #[test]
    fn pane_zoom_ends_on_focus_external_layout_and_pane_close() {
        use crate::keyguide::Action;
        let (mut app, _capture) = fixture();
        let pointer = resize_fixture(&mut app);
        app.toggle_zoom().unwrap();
        assert!(app.state.zoomed());
        app.focus("beta".into());
        assert!(!app.state.zoomed());
        assert_eq!(app.rects(pointer.size).len(), 2);

        app.toggle_zoom().unwrap();
        assert!(app.state.zoomed());
        let mut external = app.registry.clone();
        external.revision += 1;
        external.workspaces[0].windows[0].revision += 1;
        if let Some(LayoutNode::Split { ratio, .. }) = &mut external.workspaces[0].windows[0].layout
        {
            *ratio = 650;
        }
        app.apply_registry_update(
            RegistryUpdate {
                registry: external,
                gui_selection: None,
            },
            true,
        );
        assert!(!app.state.zoomed());
        assert_eq!(app.rects(pointer.size).len(), 2);

        app.toggle_zoom().unwrap();
        assert!(app.state.zoomed());
        let mut closed = app.registry.clone();
        closed.revision += 1;
        closed.workspaces[0].windows[0].revision += 1;
        closed.workspaces[0].windows[0].layout = Some(LayoutNode::Leaf {
            pane_id: "focused-pane".into(),
        });
        closed.panes.retain(|pane| pane.id != "beta");
        app.apply_registry_update(
            RegistryUpdate {
                registry: closed,
                gui_selection: None,
            },
            true,
        );
        assert!(!app.state.zoomed());
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        assert_eq!(app.rects(pointer.size).len(), 1);
        assert!(!app.supports_action(Action::ToggleZoom));
    }

    #[test]
    fn pane_zoom_retains_second_pane_when_split_collapses() {
        let (mut app, _capture) = fixture();
        attach_fixture(&mut app);
        attach_named_fixture(&mut app, "beta", "beta-view");
        app.registry.workspaces = vec![Workspace {
            id: "resize".into(),
            name: "resize".into(),
            revision: 1,
            windows: vec![Window {
                id: "resize-window".into(),
                name: "Resize".into(),
                revision: 1,
                layout: Some(LayoutNode::Split {
                    axis: Axis::Vertical,
                    ratio: 500,
                    first: Box::new(LayoutNode::Leaf {
                        pane_id: "focused-pane".into(),
                    }),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: "beta".into(),
                    }),
                }),
            }],
        }];
        for pane in &mut app.registry.panes {
            pane.workspace_id = Some("resize".into());
            pane.window_id = Some("resize-window".into());
        }
        app.state = Controller::new(&app.registry);
        app.focus("beta".into());
        app.toggle_zoom().unwrap();
        let tiny = Size {
            cols: 30,
            rows: 4,
            ..size()
        };
        let layout = app.layout_rects(tiny);
        assert_eq!(
            layout
                .iter()
                .map(|(pane, _)| pane.as_str())
                .collect::<Vec<_>>(),
            ["focused-pane"]
        );
        let presented = app.rects(tiny);
        assert_eq!(
            presented
                .iter()
                .map(|(pane, _)| pane.as_str())
                .collect::<Vec<_>>(),
            ["beta"]
        );
        app.sync_views(tiny, &layout, &presented, true).unwrap();
        assert!(app.views.contains_key("beta"));
        assert!(!app.views["beta"].retirement_requested);
        assert!(
            !app.retiring
                .iter()
                .any(|retired| retired.attached.metadata.pane_id == "beta")
        );
        app.sync_views(tiny, &layout, &presented, true).unwrap();
        assert!(app.views.contains_key("beta"));
        assert!(!app.jobs.contains("attach:beta"));
    }

    #[test]
    fn pane_zoom_settles_captured_pointer_in_hidden_sibling() {
        let (mut app, capture) = fixture();
        let pointer = resize_fixture(&mut app);
        let layout = app.layout_rects(pointer.size);
        let presented = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &presented, true)
            .unwrap();
        while capture.try_recv().is_ok() {}
        let beta = content(pointer.rects[1].1);
        pointer.send(&mut app, 2, beta.x + 2, beta.y + 2, false);
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane {
                pane_id,
                request: PaneRequest::Mouse { event, .. },
                ..
            } if pane_id == "beta" && event.action == MouseAction::Press
        ));
        assert!(matches!(app.pointer_capture, Some(PointerCapture::Pane(_))));

        app.toggle_zoom().unwrap();
        let zoomed = app.rects(pointer.size);
        app.sync_views(pointer.size, &layout, &zoomed, true)
            .unwrap();
        assert!(app.pressed_pointers.borrow().is_empty());
        assert!(!matches!(
            app.pointer_capture,
            Some(PointerCapture::Pane(_))
        ));
        let mut release = false;
        let mut hidden = false;
        while let Ok(operation) = capture.try_recv() {
            match operation {
                Operation::Pane {
                    pane_id,
                    request: PaneRequest::Mouse { event, .. },
                    ..
                } if pane_id == "beta" && event.action == MouseAction::Release => release = true,
                Operation::Pane {
                    pane_id,
                    request: PaneRequest::Update { spec, .. },
                    ..
                } if pane_id == "beta" && !spec.visible => hidden = true,
                _ => {}
            }
        }
        assert!(
            release,
            "captured pointer release must reach its original view"
        );
        assert!(hidden, "hidden sibling must lose its visible grant");
    }

    #[test]
    fn pane_zoom_suspends_hidden_loading_indicator_deadline() {
        let (mut app, _capture) = fixture();
        attach_fixture(&mut app);
        let screen = size();
        let rect = Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 6,
        };
        app.begin_pane_attach("focused-pane", rect.size(screen));
        let rects = [("focused-pane".to_string(), rect)];
        app.paint_pane_feedback(screen, &rects, &Theme::default());
        let future = Instant::now() + Duration::from_secs(10);
        assert_eq!(app.pane_feedback_timeout(1000, future), 0);
        app.paint_pane_feedback(screen, &[], &Theme::default());
        assert_eq!(app.pane_feedback_timeout(1000, future), 1000);
    }

    #[test]
    fn sidebar_zoom_availability_follows_the_selected_pane_window() {
        let (mut app, _capture) = fixture();
        attach_fixture(&mut app);
        attach_named_fixture(&mut app, "beta", "beta-view");
        let mut solo = app.registry.panes[0].clone();
        solo.id = "solo".into();
        solo.workspace_id = Some("solo".into());
        solo.window_id = Some("solo-window".into());
        app.registry.panes.push(solo);
        app.registry.workspaces = vec![
            Workspace {
                id: "resize".into(),
                name: "resize".into(),
                revision: 1,
                windows: vec![Window {
                    id: "resize-window".into(),
                    name: "Resize".into(),
                    revision: 1,
                    layout: Some(LayoutNode::Split {
                        axis: Axis::Horizontal,
                        ratio: 500,
                        first: Box::new(LayoutNode::Leaf {
                            pane_id: "focused-pane".into(),
                        }),
                        second: Box::new(LayoutNode::Leaf {
                            pane_id: "beta".into(),
                        }),
                    }),
                }],
            },
            Workspace {
                id: "solo".into(),
                name: "solo".into(),
                revision: 1,
                windows: vec![Window {
                    id: "solo-window".into(),
                    name: "Solo".into(),
                    revision: 1,
                    layout: Some(LayoutNode::Leaf {
                        pane_id: "solo".into(),
                    }),
                }],
            },
        ];
        for pane in &mut app.registry.panes[..2] {
            pane.workspace_id = Some("resize".into());
            pane.window_id = Some("resize-window".into());
        }
        app.state = Controller::new(&app.registry);
        app.state.sidebar.active = true;
        app.sidebar_backend_available = true;
        let owner = app.tree_owner();
        let select = |app: &mut App, workspace: &str, pane: &str| {
            app.sidebar_target = Some(TreeTarget {
                owner,
                node: TreeNode::Native(SidebarTarget::Pane {
                    workspace: workspace.into(),
                    pane: pane.into(),
                }),
            });
        };
        select(&mut app, "solo", "solo");
        assert!(
            !app.supports_action(crate::keyguide::Action::ToggleZoom),
            "single-pane target cannot zoom from a split display"
        );
        select(&mut app, "resize", "beta");
        assert!(
            app.supports_action(crate::keyguide::Action::ToggleZoom),
            "split-window pane target stays zoomable"
        );
        app.state.switch("solo".into(), &app.registry);
        assert_eq!(app.state.focused.as_deref(), Some("solo"));
        select(&mut app, "resize", "beta");
        assert!(
            app.supports_action(crate::keyguide::Action::ToggleZoom),
            "availability resolves the target window, not the displayed one"
        );
        select(&mut app, "solo", "solo");
        assert!(!app.supports_action(crate::keyguide::Action::ToggleZoom));
    }

    #[test]
    fn sidebar_zoom_availability_uses_the_target_owners_registry() {
        let (mut app, _) = fixture();
        let pointer = resize_fixture(&mut app);
        let own = app.tree_owner();
        let foreign_owner = TreeOwner {
            slot: 1,
            generation: 1,
        };
        let own_session = metadata_session(&app, own, SessionStatus::Online);
        let mut foreign_session =
            (*metadata_session(&app, foreign_owner, SessionStatus::Online)).clone();
        let mut foreign = app.registry.clone();
        foreign.revision += 1;
        foreign.workspaces.truncate(1);
        foreign.workspaces[0].id = "foreign".into();
        foreign.workspaces[0].windows.truncate(1);
        foreign.workspaces[0].windows[0].id = "foreign-window".into();
        match foreign.workspaces[0].windows[0].layout.as_mut().unwrap() {
            LayoutNode::Split { first, second, .. } => {
                **first = LayoutNode::Leaf {
                    pane_id: "foreign-a".into(),
                };
                **second = LayoutNode::Leaf {
                    pane_id: "foreign-b".into(),
                };
            }
            layout => {
                *layout = LayoutNode::Leaf {
                    pane_id: "foreign-a".into(),
                }
            }
        }
        foreign.panes[0].id = "foreign-a".into();
        foreign.panes[1].id = "foreign-b".into();
        for pane in &mut foreign.panes {
            pane.workspace_id = Some("foreign".into());
            pane.window_id = Some("foreign-window".into());
        }
        foreign_session.registry = Arc::new(foreign);
        app.tree
            .lock()
            .unwrap()
            .reconcile(vec![own_session, Arc::new(foreign_session)], own);
        app.state.sidebar.active = true;
        app.sidebar_backend_available = true;
        let target = TreeTarget {
            owner: foreign_owner,
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "foreign".into(),
                pane: "foreign-b".into(),
            }),
        };
        app.sidebar_target = Some(target.clone());
        assert!(
            app.supports_action(crate::keyguide::Action::ToggleZoom),
            "availability must resolve the target owner's registry"
        );
        app.open_sidebar_menu(Some(target), (0, 0), pointer.size);
        let menu = app.sidebar_menu.as_mut().expect("foreign pane menu");
        let mut found = false;
        for _ in 0..32 {
            if menu.widget.selected() == Some(&crate::keyguide::Action::ToggleZoom) {
                found = true;
                break;
            }
            menu.widget.navigate(true);
        }
        assert!(found, "foreign pane menu must offer Zoom pane");
    }

    #[test]
    fn sidebar_hover_motion_is_passive_and_clears_on_leave_and_target_switch() {
        let (mut app, capture) = fixture();
        attach_fixture(&mut app);
        show_ci_popover(&mut app);
        let mut other = app.registry.panes[0].clone();
        other.id = "other-pane".into();
        other.title = "other-pane".into();
        app.registry.panes.push(other);
        let window = &mut app.registry.workspaces[0].windows[0];
        window.layout = Some(LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(LayoutNode::Leaf {
                pane_id: "focused-pane".into(),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: "other-pane".into(),
            }),
        });
        publish_test_tree(&mut app);
        app.clear_tree_pointer();
        let own = app.tree_owner();
        let pane_target = TreeTarget {
            owner: own,
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "focused-pane".into(),
            }),
        };
        let other_target = TreeTarget {
            owner: own,
            node: TreeNode::Native(SidebarTarget::Pane {
                workspace: "workspace".into(),
                pane: "other-pane".into(),
            }),
        };
        let workspace_target = TreeTarget {
            owner: own,
            node: TreeNode::Native(SidebarTarget::Workspace("workspace".into())),
        };
        let (pane_row, other_row, workspace_row) = {
            let tree = app.tree.lock().unwrap();
            let row = |target: &TreeTarget| {
                let index = tree
                    .rows
                    .iter()
                    .position(|row| row.target.as_ref() == Some(target))
                    .expect("fixture sidebar row");
                (index - tree.scroll) as u16 + 2
            };
            (
                row(&pane_target),
                row(&other_target),
                row(&workspace_target),
            )
        };
        let tree_hits = vec![
            (pane_target.clone(), pane_row),
            (other_target.clone(), other_row),
            (workspace_target.clone(), workspace_row),
        ];
        let size = size();
        let frame = blank(size);
        let hits = Scene {
            size,
            surfaces: vec![Surface {
                id: "ui:chrome",
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                },
                frame: &frame,
                palette: None,
                content: SurfaceContent::Cells,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
            }],
        }
        .hit_map();
        let send_packet =
            |parser: &mut InputParser, demux: &mut ReplyDemux, app: &mut App, packet: &str| {
                for event in decode_input(parser, demux.feed(packet.as_bytes()), false) {
                    let ClientEvent::Mouse {
                        event,
                        button,
                        action,
                    } = event
                    else {
                        panic!("expected decoded SGR mouse event");
                    };
                    app.mouse(event, Some((button, action)), size, &[], &tree_hits, &hits)
                        .unwrap();
                }
            };
        let mut parser = InputParser::new();
        let mut demux = ReplyDemux::default();
        let mut motion = |app: &mut App, x: u16, y: u16| {
            send_packet(
                &mut parser,
                &mut demux,
                app,
                &format!("\x1b[<35;{};{}M", x + 1, y + 1),
            );
        };
        let focused = app.state.focused.clone();
        let views = app.views.len();
        let cursor = app.state.sidebar.cursor.clone();
        motion(&mut app, 3, pane_row);
        {
            let hover = app.tree.lock().unwrap().hover.clone();
            assert_eq!(hover, Some(pane_target.clone()));
            let tree = app.tree.lock().unwrap();
            let rects = app.layout_rects(size);
            assert_eq!(
                crate::controller::hovered_visible_pane(
                    tree.hover.as_ref(),
                    app.tree_owner(),
                    &rects
                ),
                Some("focused-pane")
            );
        }
        assert_eq!(app.state.focused, focused);
        assert_eq!(app.state.sidebar.cursor, cursor);
        assert_eq!(app.views.len(), views);
        assert!(app.pointer_capture.is_none());
        assert!(app.session_action.is_none());
        assert!(capture.try_recv().is_err());
        motion(&mut app, 3, other_row);
        {
            let tree = app.tree.lock().unwrap();
            let rects = app.layout_rects(size);
            assert_eq!(
                crate::controller::hovered_visible_pane(
                    tree.hover.as_ref(),
                    app.tree_owner(),
                    &rects
                ),
                Some("other-pane")
            );
        }
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        assert_eq!(app.views.len(), views);
        physical_keys(&mut app, b"x").unwrap();
        assert!(matches!(
            capture.try_recv().unwrap(),
            Operation::Pane { pane_id, request: PaneRequest::Key { .. } }
                if pane_id == "focused-pane"
        ));
        assert!(app.pointer_capture.is_none());
        motion(&mut app, 3, workspace_row);
        assert_eq!(
            app.tree.lock().unwrap().hover,
            Some(workspace_target.clone())
        );
        {
            let tree = app.tree.lock().unwrap();
            let rects = app.layout_rects(size);
            assert_eq!(
                crate::controller::hovered_visible_pane(
                    tree.hover.as_ref(),
                    app.tree_owner(),
                    &rects
                ),
                None
            );
        }
        assert_eq!(app.state.focused, focused);
        assert!(app.pointer_capture.is_none());
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        let width = app.screen_geometry(size).0.width;
        motion(&mut app, width + 5, 1);
        assert!(app.tree.lock().unwrap().hover.is_none());
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        let guide = Rect {
            x: 0,
            y: size.rows.saturating_sub(4),
            width,
            height: 4,
        };
        app.overlays.present(
            "ui:guide",
            OverlayPlacement::framed(guide, size),
            OverlayPolicy::COMPANION,
            None,
        );
        motion(&mut app, 3, guide.y + 1);
        assert!(app.tree.lock().unwrap().hover.is_none());
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        assert!(app.pointer_capture.is_none());
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        app.overlays.remove("ui:guide");
        let popup = Rect {
            x: 2,
            y: 10,
            width: 8,
            height: 3,
        };
        app.overlays.present(
            crate::popover::SURFACE_ID,
            OverlayPlacement::framed(popup, size),
            OverlayPolicy::PASSIVE,
            None,
        );
        motion(&mut app, popup.x + 2, popup.y + 1);
        assert_eq!(app.tree.lock().unwrap().hover, Some(pane_target.clone()));
        {
            let mut popup_parser = InputParser::new();
            let mut popup_demux = ReplyDemux::default();
            send_packet(
                &mut popup_parser,
                &mut popup_demux,
                &mut app,
                &format!("\x1b[<0;{};{}M", popup.x + 3, popup.y + 2),
            );
            send_packet(
                &mut popup_parser,
                &mut popup_demux,
                &mut app,
                &format!("\x1b[<32;{};2M", width + 6),
            );
            assert!(app.tree.lock().unwrap().hover.is_none());
            send_packet(
                &mut popup_parser,
                &mut popup_demux,
                &mut app,
                &format!("\x1b[<0;{};2m", width + 6),
            );
        }
        assert!(app.tree.lock().unwrap().hover.is_none());
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        motion(&mut app, popup.x + 2, popup.y + 1);
        assert_eq!(app.tree.lock().unwrap().hover, Some(pane_target.clone()));
        motion(&mut app, width + 5, 1);
        assert!(app.tree.lock().unwrap().hover.is_none());
        app.overlays.remove(crate::popover::SURFACE_ID);
        app.notify("hover notice".into());
        paint_test_toasts(&mut app, size);
        let toast_point = {
            let toasts = app.toasts.lock().unwrap();
            let card = toasts.cards().next().expect("toast card");
            (card.body.x + 1, card.body.y + 1)
        };
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        motion(&mut app, toast_point.0, toast_point.1);
        assert!(app.tree.lock().unwrap().hover.is_none());
        {
            let mut toasts = app.toasts.lock().unwrap();
            let ids: Vec<_> = toasts.cards().map(|card| card.id).collect();
            for id in ids {
                toasts.dismiss(id);
            }
        }
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        {
            let mut drag_parser = InputParser::new();
            let mut drag_demux = ReplyDemux::default();
            let mut send = |app: &mut App, packet: &str| {
                send_packet(&mut drag_parser, &mut drag_demux, app, packet);
            };
            send(&mut app, &format!("\x1b[<0;4;{}M", pane_row + 1));
            assert!(matches!(app.pointer_capture, Some(PointerCapture::Ui)));
            send(&mut app, &format!("\x1b[<32;{};2M", width + 6));
            assert!(app.tree.lock().unwrap().hover.is_none());
            send(&mut app, &format!("\x1b[<0;{};2m", width + 6));
            send(&mut app, &format!("\x1b[<0;4;{}M", pane_row + 1));
            send(&mut app, &format!("\x1b[<32;4;{}M", other_row + 1));
            assert_eq!(app.tree.lock().unwrap().hover, Some(other_target.clone()));
            send(&mut app, &format!("\x1b[<0;4;{}m", other_row + 1));
            assert_eq!(app.tree.lock().unwrap().hover, Some(other_target.clone()));
            assert!(app.session_action.is_none());
        }
        assert_eq!(app.tree.lock().unwrap().hover, Some(other_target.clone()));
        assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
        motion(&mut app, 3, pane_row);
        assert!(app.tree.lock().unwrap().hover.is_some());
        app.leave_sidebar();
        assert!(app.tree.lock().unwrap().hover.is_none());
        assert_eq!(app.state.focused, focused);
        assert_eq!(app.views.len(), views);
        assert!(app.pointer_capture.is_none());
        assert!(app.session_action.is_none());
        assert!(capture.try_recv().is_err());
    }

    #[test]
    fn pane_chrome_limits_preserve_application_frame_budgets() {
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        let rects = vec![(
            "focused-pane".to_owned(),
            Rect {
                x: 4,
                y: 0,
                width: 2800,
                height: 10,
            },
        )];
        let full_images = bkpr_tui_framework::MAX_SCENE_IMAGES - NON_PANE_SCENE_IMAGE_RESERVE;
        let full_placements =
            bkpr_tui_framework::MAX_SCENE_PLACEMENTS - NON_PANE_SCENE_PLACEMENT_RESERVE;
        let viewport = Size {
            cols: 3000,
            ..size()
        };
        let limits = app.pane_chrome_limits(&rects, viewport);
        assert_eq!(limits.images, full_images);
        assert_eq!(limits.placements, full_placements);
        {
            let frame = app
                .views
                .get_mut("focused-pane")
                .unwrap()
                .frame
                .as_mut()
                .unwrap();
            for id in 1..=500 {
                frame.images.push(Arc::new(Image {
                    id,
                    generation: 1,
                    width: 1,
                    height: 1,
                    format: PixelFormat::Rgba,
                    pixels: vec![0, 0, 0, 0],
                    source: None,
                }));
            }
            for id in 1..=3000 {
                frame.placements.push(Placement {
                    image_id: 1,
                    generation: 1,
                    placement_id: id,
                    col: 0,
                    row: 0,
                    offset_x: 0,
                    offset_y: 0,
                    width: if id == 1 { 20_001 } else { 1 },
                    height: 1,
                    source_x: 0,
                    source_y: 0,
                    source_width: 1,
                    source_height: 1,
                    layer: ImageLayer::BelowText,
                    z: 0,
                });
            }
        }
        let limits = app.pane_chrome_limits(&rects, viewport);
        assert_eq!(limits.images, full_images - 500);
        assert_eq!(limits.placements, full_placements - 3002);
        {
            let frame = app
                .views
                .get_mut("focused-pane")
                .unwrap()
                .frame
                .as_mut()
                .unwrap();
            for id in 501..=1000 {
                frame.images.push(Arc::new(Image {
                    id,
                    generation: 1,
                    width: 1,
                    height: 1,
                    format: PixelFormat::Rgba,
                    pixels: vec![0, 0, 0, 0],
                    source: None,
                }));
            }
            for id in 3001..=4000 {
                frame.placements.push(Placement {
                    image_id: 1,
                    generation: 1,
                    placement_id: id,
                    col: 0,
                    row: 0,
                    offset_x: 0,
                    offset_y: 0,
                    width: 1,
                    height: 1,
                    source_x: 0,
                    source_y: 0,
                    source_width: 1,
                    source_height: 1,
                    layer: ImageLayer::BelowText,
                    z: 0,
                });
            }
        }
        let limits = app.pane_chrome_limits(&rects, viewport);
        assert_eq!(limits.images, 0);
        assert_eq!(limits.placements, 0);
    }

    #[test]
    fn pane_chrome_limits_follow_projected_viewport_scale() {
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        let mut rects = vec![(
            "focused-pane".to_owned(),
            Rect {
                x: 4,
                y: 0,
                width: 40,
                height: 10,
            },
        )];
        app.views
            .get_mut("focused-pane")
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .placements
            .push(Placement {
                image_id: 1,
                generation: 1,
                placement_id: 1,
                col: 0,
                row: 0,
                offset_x: 0,
                offset_y: 0,
                width: 5_001,
                height: 1,
                source_x: 0,
                source_y: 0,
                source_width: 1,
                source_height: 1,
                layer: ImageLayer::BelowText,
                z: 0,
            });
        let host = Size {
            cols: 800,
            rows: 24,
            cell_width: 16,
            cell_height: 32,
        };
        let budget = bkpr_tui_framework::MAX_SCENE_PLACEMENTS - NON_PANE_SCENE_PLACEMENT_RESERVE;
        let limits = app.pane_chrome_limits(&rects, host);
        assert_eq!(
            limits.placements,
            budget - 1,
            "pane clipping leaves one tile"
        );
        rects[0].1.width = 750;
        let limits = app.pane_chrome_limits(&rects, host);
        assert_eq!(limits.placements, budget - 2, "wide pane needs two tiles");
    }

    #[test]
    fn pane_chrome_budget_failures_roll_back_the_whole_pane_group() {
        let (mut app, _) = fixture();
        attach_fixture(&mut app);
        attach_named_fixture(&mut app, "other-pane", "other-view");
        app.state.focused = Some("focused-pane".into());
        let size = size();
        let rects = vec![
            (
                "focused-pane".to_owned(),
                Rect {
                    x: 0,
                    y: 0,
                    width: 35,
                    height: 10,
                },
            ),
            (
                "other-pane".to_owned(),
                Rect {
                    x: 40,
                    y: 0,
                    width: 35,
                    height: 10,
                },
            ),
        ];
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        host.palette.insert(4, [137, 180, 250]);
        host.palette.insert(6, [148, 226, 213]);
        let mut graphics = crate::chrome_graphics::ChromeGraphics::new(None).unwrap();
        graphics.prepare(&host, size, &[]);
        graphics.prepare_panes(size, rects.iter().map(|(_, rect)| *rect));
        assert!(bkpr_unix::readable(graphics.wake_fd(), Duration::from_secs(5)).unwrap());
        assert!(graphics.drain().unwrap());
        let base_cost = |index: usize, rect: Rect| {
            let mut probe = blank(size);
            let placed = graphics.place_pane_base(
                &mut probe,
                rect,
                index,
                PANE_PLACEMENT_BASE + index as u32 * 128,
                crate::chrome_graphics::PaneBase {
                    transparent_left_gutter: false,
                    exclusions: &[],
                    limits: crate::chrome_graphics::PaneLimits {
                        images: usize::MAX,
                        placements: usize::MAX,
                    },
                },
            );
            assert!(placed);
            probe.placements.len()
        };
        let overlay_cost =
            |index: usize, rect: Rect, chrome: bkpr_tui_framework::window::PaneChrome| {
                let mut probe = blank(size);
                let content = app.pane_content(rect);
                let placed = graphics.place_pane_overlay(
                    &mut probe,
                    rect,
                    index,
                    PANE_PLACEMENT_BASE + index as u32 * 128 + 64,
                    crate::chrome_graphics::PaneOverlay {
                        chrome,
                        exclusions: std::slice::from_ref(&content),
                        limits: crate::chrome_graphics::PaneLimits {
                            images: usize::MAX,
                            placements: usize::MAX,
                        },
                    },
                );
                assert!(placed);
                probe.placements.len()
            };
        let base_total = base_cost(0, rects[0].1) + base_cost(1, rects[1].1);
        let focus = overlay_cost(
            0,
            rects[0].1,
            bkpr_tui_framework::window::PaneChrome::Focused,
        );
        let hover = overlay_cost(
            1,
            rects[1].1,
            bkpr_tui_framework::window::PaneChrome::Hovered,
        );
        let total = base_total + focus + hover;
        let available = bkpr_tui_framework::MAX_SCENE_PLACEMENTS - NON_PANE_SCENE_PLACEMENT_RESERVE;
        let set_placeholders = |app: &mut App, needed: usize| {
            let placeholders = available.checked_sub(needed).expect("fixture budget fits");
            let frame = app
                .views
                .get_mut("focused-pane")
                .unwrap()
                .frame
                .as_mut()
                .unwrap();
            frame.placements.clear();
            for placement_id in 1..=placeholders as u32 {
                frame.placements.push(Placement {
                    image_id: 1,
                    generation: 1,
                    placement_id,
                    col: 0,
                    row: 0,
                    offset_x: 0,
                    offset_y: 0,
                    width: 1,
                    height: 1,
                    source_x: 0,
                    source_y: 0,
                    source_width: 1,
                    source_height: 1,
                    layer: ImageLayer::BelowText,
                    z: 0,
                });
            }
        };
        let render = |app: &App, hovered: Option<&str>| {
            let mut chrome = blank(size);
            let mut next = Vec::new();
            app.decorate_pane_chrome(
                &graphics,
                &mut chrome,
                &rects,
                size,
                None,
                hovered,
                &mut next,
            );
            (chrome, next)
        };
        set_placeholders(&mut app, base_total - 1);
        let (chrome, next) = render(&app, None);
        assert!(next.is_empty());
        assert!(chrome.images.is_empty());
        assert!(chrome.placements.is_empty());

        set_placeholders(&mut app, total);
        let (chrome, next) = render(&app, Some("other-pane"));
        assert_eq!(next, vec![rects[0].1, rects[1].1]);
        assert!(!chrome.images.is_empty());
        assert!(!chrome.placements.is_empty());

        set_placeholders(&mut app, total - 1);
        let (chrome, next) = render(&app, Some("other-pane"));
        assert!(next.is_empty());
        assert!(chrome.images.is_empty());
        assert!(chrome.placements.is_empty());
    }

    include!("diagnostic_tests.rs");
    include!("attach_shutdown_tests.rs");
    include!("search_tests.rs");
    include!("session_stop_tests.rs");
    include!("chat_pane_tests.rs");
}
