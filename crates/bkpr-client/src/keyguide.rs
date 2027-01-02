//! Native frontend bindings and their contextual guide, kept in one source of truth.
//!
//! The local-context, atomic-action and width-bounded guide semantics follow Bkpr's
//! `crates/bkpr-zellij/src/keyguide.rs` (main, 9ad93bd). This implementation does
//! not import Zellij modes, actions, SDK keymaps or terminal-output rendering.

use bkpr_protocol::{KeyAction, KeyEvent};
use bkpr_tui_framework::chord::{Chord, ChordGroup};
use bkpr_tui_framework::{EditAction, Rect, Role, RoleSpan};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    Application,
    /// Focused-pane zoom owns the normal pane bindings plus Esc to leave zoom.
    Zoomed,
    CommandPrefix,
    Sidebar {
        selected: bool,
    },
    Sessions,
    /// Read-only sidebar allowance scrolling.
    Usage,
    Create,
    Edit,
    Confirmation,
    Finder,
    Theme,
    /// Exact native recovery selection, with local list/details navigation.
    Recovery,
    /// Recovery metadata owns navigation rather than the query field.
    RecoveryDetails,
    /// Full-resource image viewing; only dismissal is a keyboard action.
    ImageViewer,
    Chooser,
    Menu,
    Details,
    ClipboardConsent,
    /// A backend-assigned permission prompt for a workspace role.
    RoleConsent,
    History,
    Search,
    Resize,
    Chat,
    ChatChannels,
    ChatMention,
    ChatControls,
    /// A literal client-local path prompt owns editing and confirmation.
    LocalPath,
    /// Read-only member list for the selected channel.
    ChatMembers,
    /// The transcript owns keyboard focus for a question form or answer link.
    ChatQuestion,
    /// A remotely resolved form remains the keyboard owner until the user leaves it.
    ChatQuestionReview,
    /// Composer focus returned automatically after a question submission.
    ChatComposerResumed,
    /// Chat command completion, using the same bindings as mentions.
    ChatSlash,
    /// An anchored chat dropdown owns choice navigation.
    ChatDropdown,
    /// Vacant Coordinator thread with an assignment control.
    ChatAssignment,
    /// Channel composer with an available Invite member control.
    ChatInvite,
    /// Keyboard focus belongs to an action on a posted file.
    ChatAttachment {
        /// Name of the action Enter will activate.
        action: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalContext {
    Create,
    Edit,
    Confirmation,
    Finder,
    Theme,
    /// Owner-scoped native recovery without replaying saved commands.
    Recovery,
    /// Read-only metadata scrolling within the recovery picker.
    RecoveryDetails,
    /// Caller-owned full-resource image viewing.
    ImageViewer,
    Chooser,
    Menu,
    Details,
    ClipboardConsent,
    /// The session user can decide the displayed role request.
    RoleConsent,
}

/// Resolve overlapping frontend state before both dispatch and guide construction.
/// A modal owns its keys; resizing captures before the prefix, which in turn
/// overrides search/sidebar/history. `None` means the sidebar does not own focus.
#[derive(Clone, Copy, Debug, Default)]
pub struct ContextState {
    pub modal: Option<ModalContext>,
    pub resizing: bool,
    pub prefix: bool,
    pub searching: bool,
    pub sidebar: Option<bool>,
    pub history: bool,
    pub zoomed: bool,
}

impl ContextState {
    pub fn context(self) -> Context {
        if let Some(modal) = self.modal {
            return match modal {
                ModalContext::Create => Context::Create,
                ModalContext::Edit => Context::Edit,
                ModalContext::Confirmation => Context::Confirmation,
                ModalContext::Finder => Context::Finder,
                ModalContext::Theme => Context::Theme,
                ModalContext::Recovery => Context::Recovery,
                ModalContext::RecoveryDetails => Context::RecoveryDetails,
                ModalContext::ImageViewer => Context::ImageViewer,
                ModalContext::Chooser => Context::Chooser,
                ModalContext::Menu => Context::Menu,
                ModalContext::Details => Context::Details,
                ModalContext::ClipboardConsent => Context::ClipboardConsent,
                ModalContext::RoleConsent => Context::RoleConsent,
            };
        }
        if self.resizing {
            Context::Resize
        } else if self.prefix {
            Context::CommandPrefix
        } else if self.searching {
            Context::Search
        } else if let Some(selected) = self.sidebar {
            Context::Sidebar { selected }
        } else if self.history {
            Context::History
        } else if self.zoomed {
            Context::Zoomed
        } else {
            Context::Application
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}
impl Direction {
    pub fn key(self) -> &'static str {
        match self {
            Self::Left => "ArrowLeft",
            Self::Right => "ArrowRight",
            Self::Up => "ArrowUp",
            Self::Down => "ArrowDown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation {
    Previous,
    Next,
    First,
    Last,
    PagePrevious,
    PageNext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAction {
    LineUp,
    LineDown,
    PageUp,
    PageDown,
    Oldest,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatAction {
    Create,
    Manage,
    /// Switch between the selected channel's thread and member list.
    Members,
    MarkRead,
    /// Open the explicit client-local file selector.
    Attach,
    /// Select the previous or next row in the draft attachment list.
    MoveFile(i8),
    /// Remove the selected draft attachment.
    RemoveFile,
    /// Stop the active attachment transfer before posting.
    CancelUpload,
    /// Confirm the exact path entered in the local prompt.
    ConfirmPath,
    Retry,
    Send,
    Newline,
    /// Edits the active message draft without changing chat focus.
    Edit(EditAction),
    /// Opens or dismisses the explicit keyboard channel chooser.
    ChannelChooser,
    Choose,
    /// Move keyboard focus from the composer to a visible attachment.
    FocusAttachment,
    /// Reveal the oldest unanswered form in the selected channel.
    OldestQuestion,
    /// Give keyboard focus to a visible answer's link to its form.
    FocusQuestionAnswer,
    /// Pick the focused radio or checkbox option.
    QuestionPick,
    /// Re-arm the composer's Enter binding without sending the draft.
    ResumeComposer,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    CommandPrefix,
    SendPrefix,
    ToggleSidebar,
    ToggleChrome,
    EnterSessions,
    ReconnectSession,
    /// Stop the selected session runtime without deleting its recovery metadata.
    StopSession,
    RefreshCi,
    LeaveSidebar,
    /// Move keyboard focus into the sidebar usage card.
    FocusUsage,
    /// Switch the shared usage card between compact rows and complete native details.
    ToggleUsageDetails,
    Navigate(Navigation),
    CycleView,
    CycleField,
    FoldSidebar,
    UnfoldSidebar,
    ToggleFoldSidebar,
    ActivateSelected,
    CreateWorkspace,
    /// A separate terminal within the selected workspace, not a split.
    CreateTerminal,
    RenameSelected,
    /// Close the selected product entity, not merely remove it from a layout.
    CloseSelected,
    /// Attach an existing RFB source to the current window.
    AttachDisplay,
    /// Launch an app on a new daemon-owned display.
    LaunchDisplay,
    /// Ask to control the focused graphical pane from this attachment.
    TakeDisplayControl,
    /// Choose a live agent to control the focused graphical pane.
    GrantDisplayControl,
    OpenFinder,
    OpenThemes,
    /// Inspect and explicitly resume saved native conversations on their owner.
    OpenRecovery,
    /// Refresh eligibility without retrying a native resume.
    RefreshRecovery,
    /// Inspect retained failure details without retrying an operation.
    ShowDiagnostics,
    Submit,
    CycleChoice,
    ActivateChoice,
    Cancel,
    AllowClipboard,
    DenyClipboard,
    /// Approve the exact workspace role request shown in the modal.
    ApproveRole,
    /// Deny the exact workspace role request shown in the modal.
    DenyRole,
    Edit(EditAction),
    Detach,
    StartSearch,
    StartHistory,
    StartResize,
    CopySelection,
    ProjectDetails,
    ReopenPane,
    SplitHorizontal,
    SplitVertical,
    RemovePaneFromLayout,
    /// Focus the workspace chat pane, reopening it when closed.
    OpenChat,
    /// Bring the chat beside the focused pane, or move a focused chat to its own window.
    MoveChat,
    /// Toggle the client-local full-window presentation of the focused pane.
    ToggleZoom,
    /// Leave the focused pane's client-local full-window presentation.
    ExitZoom,
    PreviousWorkspace,
    NextWorkspace,
    NextPane,
    FocusPane(Direction),
    MovePane(Direction),
    History(HistoryAction),
    NextMatch,
    PreviousMatch,
    Resize {
        direction: Direction,
        cells: u16,
    },
    FinishResize,
    Chat(ChatAction),
}

impl Action {
    pub fn description(self, context: Context) -> &'static str {
        match self {
            Self::CommandPrefix => "commands",
            Self::SendPrefix => "send Ctrl-b to app",
            Self::ToggleSidebar if matches!(context, Context::Sidebar { .. }) => "return to app",
            Self::ToggleSidebar => "sidebar",
            Self::EnterSessions => "sessions",
            Self::ReconnectSession => "force reconnect session",
            Self::StopSession => "stop session, keep recovery",
            Self::RefreshCi => "refresh checks",
            Self::LeaveSidebar if context == Context::Usage => "return to sidebar",
            Self::LeaveSidebar => "return to app",
            Self::FocusUsage => "usage limits",
            Self::ToggleUsageDetails => "summary / details",
            Self::Navigate(Navigation::Previous)
                if matches!(
                    context,
                    Context::Details
                        | Context::Usage
                        | Context::RecoveryDetails
                        | Context::ChatMembers
                        | Context::RoleConsent
                ) =>
            {
                "scroll up"
            }
            Self::Navigate(Navigation::Next)
                if matches!(
                    context,
                    Context::Details
                        | Context::Usage
                        | Context::RecoveryDetails
                        | Context::ChatMembers
                        | Context::RoleConsent
                ) =>
            {
                "scroll down"
            }
            Self::Navigate(Navigation::Previous) if context == Context::Create => {
                "previous suggestion"
            }
            Self::Navigate(Navigation::Next) if context == Context::Create => "next suggestion",
            Self::Navigate(Navigation::Previous) => "select previous",
            Self::Navigate(Navigation::Next) => "select next",
            Self::Navigate(Navigation::First) if context == Context::ChatMembers => "scroll to top",
            Self::Navigate(Navigation::Last) if context == Context::ChatMembers => {
                "scroll to bottom"
            }
            Self::Navigate(Navigation::First) => "first item",
            Self::Navigate(Navigation::Last) => "last item",
            Self::Navigate(Navigation::PagePrevious) => "page up",
            Self::Navigate(Navigation::PageNext) => "page down",
            Self::CycleView if matches!(context, Context::Recovery | Context::RecoveryDetails) => {
                "list / details"
            }
            Self::CycleView => "cycle input / list / preview",
            Self::CycleField => "next field",
            Self::FoldSidebar => "fold workspace",
            Self::UnfoldSidebar => "unfold workspace",
            Self::ToggleFoldSidebar => "fold / unfold workspace",
            Self::ActivateSelected => "activate",
            Self::CreateWorkspace => "new workspace",
            Self::CreateTerminal => "new window",
            Self::RenameSelected => "rename",
            Self::CloseSelected => "close",
            Self::AttachDisplay => "attach display",
            Self::LaunchDisplay => "launch graphical app",
            Self::TakeDisplayControl => "take display control",
            Self::GrantDisplayControl => "grant display control",
            Self::OpenFinder => "find panes",
            Self::OpenThemes => "themes",
            Self::OpenRecovery => "resume conversation",
            Self::RefreshRecovery => "refresh saved conversations",
            Self::ShowDiagnostics => "diagnostics",
            Self::Submit => match context {
                Context::Create => "create",
                Context::Edit => "save",
                Context::Recovery => "resume",
                Context::Finder => "open",
                Context::Theme => "choose theme",
                Context::Chooser => "open new shell",
                Context::RecoveryDetails => "resume",
                _ => "confirm",
            },
            Self::CycleChoice => "switch button",
            Self::ActivateChoice => "activate button",
            Self::Cancel if matches!(context, Context::Recovery | Context::RecoveryDetails) => {
                "close picker"
            }
            Self::Cancel => match context {
                Context::Finder => "close finder",
                Context::Search => "close search",
                Context::Details => "close inspector",
                Context::ImageViewer => "close image",
                Context::RoleConsent => "dismiss without deciding",
                _ => "cancel",
            },
            Self::AllowClipboard => "allow clipboard access",
            Self::DenyClipboard => "deny clipboard access",
            Self::ApproveRole => "approve role",
            Self::DenyRole => "deny role",
            Self::Edit(EditAction::Left) => "cursor left",
            Self::Edit(EditAction::Right) => "cursor right",
            Self::Edit(EditAction::WordLeft) => "previous word",
            Self::Edit(EditAction::WordRight) => "next word",
            Self::Edit(EditAction::Home) if context == Context::Finder => "start of query",
            Self::Edit(EditAction::End) if context == Context::Finder => "end of query",
            Self::Edit(EditAction::Home) if context == Context::RecoveryDetails => {
                "scroll to start"
            }
            Self::Edit(EditAction::End) if context == Context::RecoveryDetails => "scroll to end",
            Self::Edit(EditAction::Home) if context == Context::Recovery => "jump to start",
            Self::Edit(EditAction::End) if context == Context::Recovery => "jump to end",
            Self::Edit(EditAction::Home) => "start of field",
            Self::Edit(EditAction::End) => "end of field",
            Self::Edit(EditAction::Backspace) => "erase previous",
            Self::Edit(EditAction::Delete) => "erase next",
            Self::Edit(EditAction::DeletePreviousWord) => "erase previous word",
            Self::Edit(EditAction::DeleteToLineStart) => "erase to line start",
            Self::Edit(EditAction::DeleteToLineEnd) => "erase to line end",
            Self::Edit(EditAction::Clear) => "clear field",
            Self::Detach => "detach",
            Self::ToggleChrome => "toggle fancy chrome",
            Self::StartSearch => "search history",
            Self::StartHistory => "history",
            Self::StartResize => "resize pane",
            Self::CopySelection => "copy selection",
            Self::ProjectDetails => "project details",
            Self::ReopenPane => "reopen shell",
            Self::SplitHorizontal => "split side by side",
            Self::SplitVertical => "split above / below",
            Self::RemovePaneFromLayout => "remove from layout",
            Self::OpenChat => "workspace chat",
            Self::MoveChat => "move chat here / to window",
            Self::ToggleZoom => "toggle pane zoom",
            Self::ExitZoom => "exit zoom",
            Self::PreviousWorkspace => "previous workspace",
            Self::NextWorkspace => "next workspace",
            Self::NextPane => "next pane",
            Self::FocusPane(Direction::Left) => "focus left",
            Self::FocusPane(Direction::Right) => "focus right",
            Self::FocusPane(Direction::Up) => "focus up",
            Self::FocusPane(Direction::Down) => "focus down",
            Self::MovePane(Direction::Left) => "move pane left",
            Self::MovePane(Direction::Right) => "move pane right",
            Self::MovePane(Direction::Up) => "move pane up",
            Self::MovePane(Direction::Down) => "move pane down",
            Self::History(HistoryAction::LineUp) => "line up",
            Self::History(HistoryAction::LineDown) => "line down",
            Self::History(HistoryAction::PageUp) => "page up",
            Self::History(HistoryAction::PageDown) => "page down",
            Self::History(HistoryAction::Oldest) => "oldest history",
            Self::History(HistoryAction::Live) => "return to live",
            Self::NextMatch => "next match",
            Self::PreviousMatch => "previous match",
            Self::Resize { direction, cells } => match (direction, cells > 1) {
                (Direction::Left, false) => "resize left",
                (Direction::Right, false) => "resize right",
                (Direction::Up, false) => "resize up",
                (Direction::Down, false) => "resize down",
                (Direction::Left, true) => "resize left 5 cells",
                (Direction::Right, true) => "resize right 5 cells",
                (Direction::Up, true) => "resize up 5 cells",
                (Direction::Down, true) => "resize down 5 cells",
            },
            Self::FinishResize => "finish resize",
            Self::Chat(action) => match action {
                ChatAction::Create => "new channel",
                ChatAction::Manage => "channel settings",
                ChatAction::Members if context == Context::ChatMembers => "return to thread",
                ChatAction::Members => "channel members",
                ChatAction::MarkRead => "mark channel read",
                ChatAction::Attach => "attach local file",
                ChatAction::MoveFile(delta) if delta < 0 => "previous attached file",
                ChatAction::MoveFile(_) => "next attached file",
                ChatAction::RemoveFile => "remove selected file",
                ChatAction::CancelUpload => "cancel attachment upload",
                ChatAction::ConfirmPath => "confirm path",
                ChatAction::Retry => "retry identical post",
                ChatAction::Send => "send message",
                ChatAction::Newline => "add a line",
                ChatAction::Edit(EditAction::Home) => "start of line",
                ChatAction::Edit(EditAction::End) => "end of line",
                ChatAction::Edit(edit) => Self::Edit(edit).description(context),
                ChatAction::ChannelChooser if context == Context::ChatChannels => "close chooser",
                ChatAction::FocusAttachment => "focus posted files",
                ChatAction::OldestQuestion => "jump to oldest question",
                ChatAction::FocusQuestionAnswer => "focus answer link",
                ChatAction::QuestionPick => "pick option",
                ChatAction::ResumeComposer => "enable Enter to send",
                ChatAction::ChannelChooser => "choose channel",
                ChatAction::Choose => match context {
                    Context::ChatAttachment { action } => action,
                    Context::ChatMention => "select agent mention",
                    Context::ChatSlash => "complete command",
                    Context::ChatDropdown => "select agent",
                    Context::ChatAssignment => "assign coordinator",
                    Context::ChatInvite => "invite member",
                    Context::ChatQuestion => "activate form control or answer link",
                    _ => "open channel",
                },
                ChatAction::Back => match context {
                    Context::ChatChannels => "return to composer",
                    Context::ChatMembers => "return to thread",
                    Context::ChatMention => "cancel mention",
                    Context::ChatSlash => "cancel completion",
                    Context::ChatDropdown => "close dropdown",
                    Context::ChatAttachment { .. } => "return to composer",
                    Context::ChatControls => "close settings",
                    _ => "return to composer",
                },
            },
        }
    }
}

const APPLICATION: u32 = 1;
const PREFIX: u32 = 1 << 1;
const SIDEBAR: u32 = 1 << 2;
const CREATE: u32 = 1 << 3;
const EDIT: u32 = 1 << 4;
const CONFIRM: u32 = 1 << 5;
const FINDER: u32 = 1 << 6;
const HISTORY: u32 = 1 << 7;
const SEARCH: u32 = 1 << 8;
const RESIZE: u32 = 1 << 9;
const CHOOSER: u32 = 1 << 10;
const DETAILS: u32 = 1 << 11;
const CLIPBOARD_CONSENT: u32 = 1 << 12;
const THEME: u32 = 1 << 13;
const SESSIONS: u32 = 1 << 14;
const RECOVERY: u32 = 1 << 15;
const IMAGE_VIEWER: u32 = 1 << 16;
const MENU: u32 = 1 << 17;
const CHAT: u32 = 1 << 18;
const CHAT_CHANNELS: u32 = 1 << 19;
const CHAT_MENTION: u32 = 1 << 20;
const CHAT_CONTROLS: u32 = 1 << 21;
const CHAT_MEMBERS: u32 = 1 << 22;
const ROLE_CONSENT: u32 = 1 << 23;
const CHAT_DROPDOWN: u32 = 1 << 24;
const CHAT_ASSIGNMENT: u32 = 1 << 25;
const CHAT_INVITE: u32 = 1 << 26;
const CHAT_ATTACHMENT: u32 = 1 << 28;
const LOCAL_PATH: u32 = 1 << 27;
const USAGE: u32 = 1 << 29;
const ZOOMED: u32 = 1 << 30;
const CHAT_QUESTION: u32 = 1 << 31;
// Shared presentation rows apply wherever their actions are bound.
const ALL_CONTEXTS: u32 = u32::MAX;
const CHAT_COMPOSER: u32 = CHAT | CHAT_MENTION;
const CHAT_VIEW: u32 = CHAT_COMPOSER | CHAT_CHANNELS;
const ALT: u16 = 4;
const SHIFT: u16 = 1;
const CTRL: u16 = 2;
const LOCKS: u16 = 16 | 32;

// Protocol modifier bits are shift/control/alt/super in the low four bits.
// Physical bindings select their structured labels at const construction, so
// every combination is supported without a render-time parser or panic.
const MODIFIER_LABELS: [&[&str]; 16] = [
    &[],
    &["Shift"],
    &["Ctrl"],
    &["Ctrl", "Shift"],
    &["Alt"],
    &["Alt", "Shift"],
    &["Ctrl", "Alt"],
    &["Ctrl", "Alt", "Shift"],
    &["Super"],
    &["Shift", "Super"],
    &["Ctrl", "Super"],
    &["Ctrl", "Shift", "Super"],
    &["Alt", "Super"],
    &["Alt", "Shift", "Super"],
    &["Ctrl", "Alt", "Super"],
    &["Ctrl", "Alt", "Shift", "Super"],
];

impl Context {
    fn mask(self) -> u32 {
        match self {
            Self::Application => APPLICATION,
            Self::Zoomed => APPLICATION | ZOOMED,
            Self::CommandPrefix => PREFIX,
            Self::Sidebar { .. } => SIDEBAR,
            Self::Sessions => SESSIONS,
            Self::Usage => USAGE,
            Self::Create => CREATE,
            Self::Edit => EDIT,
            Self::Confirmation => CONFIRM,
            Self::Finder => FINDER,
            Self::Theme => THEME,
            Self::Recovery => RECOVERY,
            Self::RecoveryDetails => RECOVERY,
            Self::ImageViewer => IMAGE_VIEWER,
            Self::History => HISTORY,
            Self::Search => SEARCH,
            Self::Resize => RESIZE,
            Self::Chooser => CHOOSER,
            Self::Menu => MENU,
            Self::Details => DETAILS,
            Self::ClipboardConsent => CLIPBOARD_CONSENT,
            Self::RoleConsent => ROLE_CONSENT,
            Self::Chat | Self::ChatComposerResumed => CHAT,
            Self::ChatChannels => CHAT_CHANNELS,
            Self::ChatMention => CHAT_MENTION,
            Self::ChatSlash => CHAT_MENTION,
            Self::ChatDropdown => CHAT_DROPDOWN,
            Self::ChatAssignment => CHAT_ASSIGNMENT,
            Self::ChatInvite => CHAT | CHAT_INVITE,
            Self::ChatAttachment { .. } => CHAT_ATTACHMENT,
            Self::ChatControls => CHAT_CONTROLS,
            Self::LocalPath => LOCAL_PATH,
            Self::ChatMembers => CHAT_MEMBERS,
            Self::ChatQuestion | Self::ChatQuestionReview => CHAT_QUESTION,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Key {
    Physical(&'static str, u16),
    /// Match produced text, including shifted punctuation and uppercase letters.
    /// Shift is allowed, but Ctrl/Alt/Super are never text-binding aliases.
    Text(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    contexts: u32,
    key: Key,
    selected: bool,
    repeat: bool,
    discoverable: bool,
    /// Structured display chord; produced-text bindings have no extra modifier.
    pub chord: Chord<'static>,
    pub action: Action,
    pub priority: u8,
}

impl Binding {
    fn available(self, context: Context) -> bool {
        self.contexts & context.mask() != 0
            && match (context, self.action) {
                (Context::ChatComposerResumed, Action::Chat(ChatAction::Send)) => false,
                (_, Action::Chat(ChatAction::ResumeComposer)) => {
                    context == Context::ChatComposerResumed
                }
                (
                    Context::ChatQuestionReview,
                    Action::Chat(
                        ChatAction::Edit(_)
                        | ChatAction::Choose
                        | ChatAction::QuestionPick
                        | ChatAction::Newline,
                    )
                    | Action::Navigate(_),
                ) => false,
                _ => true,
            }
            && !(context == Context::RecoveryDetails
                && matches!(
                    self.action,
                    Action::Edit(E::Left | E::Right | E::Backspace | E::Delete | E::Clear)
                ))
            && (!self.selected
                || matches!(
                    context,
                    Context::Sidebar { selected: true } | Context::Sessions
                ))
    }

    pub fn matches(self, event: &KeyEvent) -> bool {
        if event.action == KeyAction::Release || event.action == KeyAction::Repeat && !self.repeat {
            return false;
        }
        let modifiers = event.modifiers & !LOCKS;
        match self.key {
            Key::Physical(key, required) => event.key == key && modifiers == required,
            Key::Text(text) => event.text == text && modifiers & !SHIFT == 0,
        }
    }
}

const fn physical(
    contexts: u32,
    key: &'static str,
    modifiers: u16,
    keycap: &'static str,
    action: Action,
    priority: u8,
    repeat: bool,
) -> Binding {
    // Locks are ignored by dispatch, and cannot be required by a binding.
    assert!(modifiers < MODIFIER_LABELS.len() as u16);
    Binding {
        contexts,
        key: Key::Physical(key, modifiers),
        selected: false,
        repeat,
        discoverable: true,
        chord: Chord {
            key: keycap,
            modifiers: MODIFIER_LABELS[modifiers as usize],
        },
        action,
        priority,
    }
}

const fn text(contexts: u32, key: &'static str, action: Action, priority: u8) -> Binding {
    Binding {
        contexts,
        key: Key::Text(key),
        selected: false,
        repeat: false,
        discoverable: true,
        chord: Chord {
            key,
            modifiers: &[],
        },
        action,
        priority,
    }
}

const fn selected(mut binding: Binding) -> Binding {
    binding.selected = true;
    binding
}

const fn repeating(mut binding: Binding) -> Binding {
    binding.repeat = true;
    binding
}

use Action as A;
use Direction as D;
use EditAction as E;
use HistoryAction as H;
use Navigation as N;

const fn chat_edit(
    key: &'static str,
    modifiers: u16,
    keycap: &'static str,
    edit: EditAction,
    priority: u8,
) -> Binding {
    let mut binding = physical(
        CHAT_COMPOSER | CHAT_QUESTION,
        key,
        modifiers,
        keycap,
        A::Chat(ChatAction::Edit(edit)),
        priority,
        true,
    );
    binding.discoverable = false;
    binding
}

// These definitions drive lookup and the contextual popup. Prefix commands are
// deliberately single-press operations; repeated destructive/create commands
// must never execute because the command key was held down.
// Session roots and native rows share tree navigation; only session roots offer
// reconnect, and native management remains tied to an owning native context.
static BINDINGS: &[Binding] = &[
    text(SESSIONS, "R", A::ReconnectSession, 5),
    text(SESSIONS, "s", A::StopSession, 6),
    selected(text(SIDEBAR, "R", A::RefreshCi, 6)),
    text(SIDEBAR | SESSIONS, "u", A::FocusUsage, 7),
    physical(USAGE, "Escape", 0, "Esc", A::LeaveSidebar, 0, false),
    physical(USAGE, "Enter", 0, "Enter", A::ToggleUsageDetails, 1, false),
    physical(USAGE, "ArrowUp", 0, "↑", A::Navigate(N::Previous), 1, true),
    physical(USAGE, "ArrowDown", 0, "↓", A::Navigate(N::Next), 2, true),
    physical(
        USAGE,
        "PageUp",
        0,
        "PgUp",
        A::Navigate(N::PagePrevious),
        3,
        true,
    ),
    physical(
        USAGE,
        "PageDown",
        0,
        "PgDn",
        A::Navigate(N::PageNext),
        4,
        true,
    ),
    physical(USAGE, "Home", 0, "Home", A::Navigate(N::First), 5, true),
    physical(USAGE, "End", 0, "End", A::Navigate(N::Last), 6, true),
    physical(
        APPLICATION
            | SIDEBAR
            | SESSIONS
            | HISTORY
            | SEARCH
            | RESIZE
            | CHAT_VIEW
            | CHAT_CONTROLS
            | CHAT_MEMBERS
            | CHAT_QUESTION
            | LOCAL_PATH,
        "KeyB",
        CTRL,
        "b",
        A::CommandPrefix,
        1,
        false,
    ),
    physical(ZOOMED, "Escape", 0, "Esc", A::ExitZoom, 0, false),
    physical(
        APPLICATION
            | SIDEBAR
            | SESSIONS
            | HISTORY
            | CHAT_VIEW
            | CHAT_CONTROLS
            | CHAT_MEMBERS
            | CHAT_QUESTION,
        "Space",
        CTRL,
        "Space",
        A::ToggleSidebar,
        0,
        false,
    ),
    physical(
        CHAT,
        "KeyJ",
        ALT,
        "j",
        A::Chat(ChatAction::FocusAttachment),
        6,
        false,
    ),
    physical(
        CHAT_COMPOSER | CHAT_QUESTION,
        "KeyQ",
        ALT,
        "q",
        A::Chat(ChatAction::OldestQuestion),
        6,
        false,
    ),
    physical(
        CHAT_COMPOSER | CHAT_QUESTION,
        "KeyY",
        ALT,
        "y",
        A::Chat(ChatAction::FocusQuestionAnswer),
        7,
        false,
    ),
    physical(
        CHAT_QUESTION,
        "Tab",
        0,
        "Tab",
        A::Navigate(N::Next),
        2,
        true,
    ),
    physical(
        CHAT_QUESTION,
        "Tab",
        SHIFT,
        "Tab",
        A::Navigate(N::Previous),
        3,
        true,
    ),
    physical(
        CHAT_QUESTION,
        "ArrowUp",
        0,
        "↑",
        A::Navigate(N::Previous),
        3,
        true,
    ),
    physical(
        CHAT_QUESTION,
        "ArrowDown",
        0,
        "↓",
        A::Navigate(N::Next),
        2,
        true,
    ),
    physical(
        CHAT_QUESTION,
        "Space",
        0,
        "Space",
        A::Chat(ChatAction::QuestionPick),
        4,
        false,
    ),
    physical(
        CHAT_QUESTION,
        "Enter",
        0,
        "Enter",
        A::Chat(ChatAction::Choose),
        5,
        false,
    ),
    physical(
        CHAT_QUESTION,
        "Escape",
        0,
        "Esc",
        A::Chat(ChatAction::Back),
        0,
        false,
    ),
    physical(
        CHAT_ATTACHMENT,
        "Tab",
        0,
        "Tab",
        A::Navigate(N::Next),
        2,
        true,
    ),
    physical(
        CHAT_ATTACHMENT,
        "Tab",
        SHIFT,
        "Tab",
        A::Navigate(N::Previous),
        3,
        true,
    ),
    physical(
        CHAT,
        "Enter",
        0,
        "Enter",
        A::Chat(ChatAction::Send),
        2,
        false,
    ),
    physical(
        CHAT,
        "Escape",
        0,
        "Esc",
        A::Chat(ChatAction::ResumeComposer),
        1,
        false,
    ),
    physical(
        CHAT_COMPOSER | CHAT_QUESTION,
        "Enter",
        SHIFT,
        "Enter",
        A::Chat(ChatAction::Newline),
        3,
        false,
    ),
    chat_edit("Home", 0, "Home", E::Home, 13),
    chat_edit("KeyA", CTRL, "a", E::Home, 13),
    chat_edit("End", 0, "End", E::End, 14),
    chat_edit("KeyE", CTRL, "e", E::End, 14),
    chat_edit("KeyW", CTRL, "w", E::DeletePreviousWord, 15),
    chat_edit("KeyU", CTRL, "u", E::DeleteToLineStart, 16),
    chat_edit("KeyK", CTRL, "k", E::DeleteToLineEnd, 17),
    chat_edit("ArrowLeft", 0, "←", E::Left, 20),
    chat_edit("ArrowRight", 0, "→", E::Right, 20),
    chat_edit("KeyF", CTRL, "f", E::Right, 20),
    chat_edit("ArrowLeft", CTRL, "←", E::WordLeft, 21),
    chat_edit("KeyB", ALT, "b", E::WordLeft, 21),
    chat_edit("ArrowRight", CTRL, "→", E::WordRight, 22),
    chat_edit("KeyF", ALT, "f", E::WordRight, 22),
    chat_edit("Backspace", 0, "Backspace", E::Backspace, 23),
    chat_edit("KeyH", CTRL, "h", E::Backspace, 23),
    chat_edit("Delete", 0, "Del", E::Delete, 23),
    chat_edit("KeyD", CTRL, "d", E::Delete, 23),
    physical(
        CHAT | CHAT_CHANNELS,
        "Tab",
        0,
        "Tab",
        A::Chat(ChatAction::ChannelChooser),
        4,
        false,
    ),
    physical(
        CHAT_CHANNELS | CHAT_MENTION | CHAT_DROPDOWN | CHAT_ATTACHMENT,
        "Enter",
        0,
        "Enter",
        A::Chat(ChatAction::Choose),
        2,
        false,
    ),
    physical(
        CHAT_MENTION,
        "Tab",
        0,
        "Tab",
        A::Chat(ChatAction::Choose),
        2,
        false,
    ),
    physical(
        CHAT_VIEW | CHAT_CONTROLS | CHAT_MEMBERS | CHAT_DROPDOWN | CHAT_ATTACHMENT,
        "Escape",
        0,
        "Esc",
        A::Chat(ChatAction::Back),
        5,
        false,
    ),
    physical(
        CHAT_VIEW,
        "KeyN",
        CTRL,
        "n",
        A::Chat(ChatAction::Create),
        10,
        false,
    ),
    physical(
        CHAT_VIEW,
        "KeyE",
        ALT,
        "e",
        A::Chat(ChatAction::Manage),
        11,
        false,
    ),
    physical(
        CHAT_VIEW | CHAT_MEMBERS,
        "KeyU",
        ALT,
        "u",
        A::Chat(ChatAction::Members),
        5,
        false,
    ),
    physical(
        CHAT_VIEW,
        "KeyM",
        ALT,
        "m",
        A::Chat(ChatAction::MarkRead),
        12,
        false,
    ),
    physical(
        CHAT_VIEW,
        "KeyR",
        CTRL,
        "r",
        A::Chat(ChatAction::Retry),
        2,
        false,
    ),
    physical(
        CHAT_COMPOSER,
        "KeyA",
        ALT,
        "a",
        A::Chat(ChatAction::Attach),
        4,
        false,
    ),
    physical(
        CHAT_COMPOSER,
        "ArrowUp",
        ALT,
        "↑",
        A::Chat(ChatAction::MoveFile(-1)),
        21,
        true,
    ),
    physical(
        CHAT_COMPOSER,
        "ArrowDown",
        ALT,
        "↓",
        A::Chat(ChatAction::MoveFile(1)),
        22,
        true,
    ),
    physical(
        CHAT_COMPOSER,
        "Delete",
        ALT,
        "Del",
        A::Chat(ChatAction::RemoveFile),
        23,
        false,
    ),
    physical(
        CHAT_COMPOSER,
        "KeyX",
        ALT,
        "x",
        A::Chat(ChatAction::CancelUpload),
        2,
        false,
    ),
    physical(
        CHAT_VIEW | CHAT_MEMBERS | CHAT_QUESTION,
        "PageUp",
        0,
        "PgUp",
        A::History(H::PageUp),
        6,
        true,
    ),
    physical(
        CHAT_VIEW | CHAT_MEMBERS | CHAT_QUESTION,
        "PageDown",
        0,
        "PgDn",
        A::History(H::PageDown),
        7,
        true,
    ),
    physical(
        CHAT_VIEW | CHAT_QUESTION,
        "End",
        CTRL,
        "End",
        A::History(H::Live),
        8,
        false,
    ),
    physical(
        CHAT_CHANNELS | CHAT_MENTION | CHAT_MEMBERS | CHAT_DROPDOWN,
        "ArrowUp",
        0,
        "↑",
        A::Navigate(N::Previous),
        6,
        true,
    ),
    physical(
        CHAT_CHANNELS | CHAT_MENTION | CHAT_MEMBERS | CHAT_DROPDOWN,
        "ArrowDown",
        0,
        "↓",
        A::Navigate(N::Next),
        6,
        true,
    ),
    physical(
        CHAT_CHANNELS | CHAT_MEMBERS,
        "Home",
        0,
        "Home",
        A::Navigate(N::First),
        8,
        false,
    ),
    physical(
        CHAT_CHANNELS | CHAT_MEMBERS,
        "End",
        0,
        "End",
        A::Navigate(N::Last),
        9,
        false,
    ),
    physical(
        APPLICATION,
        "PageUp",
        SHIFT,
        "PgUp",
        A::History(H::PageUp),
        10,
        true,
    ),
    physical(
        APPLICATION,
        "PageDown",
        SHIFT,
        "PgDn",
        A::History(H::PageDown),
        11,
        true,
    ),
    physical(PREFIX, "KeyB", CTRL, "b", A::SendPrefix, 80, false),
    physical(PREFIX, "Escape", 0, "Esc", A::Cancel, 0, false),
    text(SIDEBAR | SESSIONS, "S", A::EnterSessions, 2),
    text(PREFIX, "/", A::StartSearch, 10),
    text(PREFIX, "s", A::StartHistory, 11),
    text(PREFIX, "e", A::StartResize, 12),
    text(PREFIX, "y", A::CopySelection, 13),
    text(PREFIX, "i", A::ProjectDetails, 30),
    text(PREFIX, "g", A::ToggleChrome, 31),
    text(PREFIX, "t", A::OpenThemes, 32),
    text(PREFIX, "r", A::OpenRecovery, 34),
    text(PREFIX, "V", A::AttachDisplay, 45),
    text(PREFIX, "G", A::LaunchDisplay, 46),
    text(PREFIX, "C", A::TakeDisplayControl, 47),
    text(PREFIX, "A", A::GrantDisplayControl, 48),
    physical(RECOVERY, "KeyR", CTRL, "r", A::RefreshRecovery, 3, false),
    text(PREFIX, "!", A::ShowDiagnostics, 33),
    text(PREFIX, "R", A::ReopenPane, 42),
    text(PREFIX, "n", A::SplitHorizontal, 21),
    text(PREFIX, "%", A::SplitHorizontal, 21),
    text(PREFIX, "\"", A::SplitVertical, 22),
    text(PREFIX, "x", A::RemovePaneFromLayout, 43),
    text(PREFIX, "z", A::ToggleZoom, 23),
    text(PREFIX, "c", A::OpenChat, 24),
    text(PREFIX, "m", A::MoveChat, 25),
    text(PREFIX, "[", A::PreviousWorkspace, 16),
    text(PREFIX, "]", A::NextWorkspace, 17),
    text(PREFIX, "d", A::Detach, 90),
    physical(PREFIX, "Tab", 0, "Tab", A::NextPane, 18, false),
    physical(PREFIX, "ArrowLeft", 0, "←", A::FocusPane(D::Left), 2, false),
    physical(
        PREFIX,
        "ArrowRight",
        0,
        "→",
        A::FocusPane(D::Right),
        3,
        false,
    ),
    physical(PREFIX, "ArrowUp", 0, "↑", A::FocusPane(D::Up), 4, false),
    physical(PREFIX, "ArrowDown", 0, "↓", A::FocusPane(D::Down), 5, false),
    physical(
        PREFIX,
        "ArrowLeft",
        SHIFT,
        "←",
        A::MovePane(D::Left),
        6,
        false,
    ),
    physical(
        PREFIX,
        "ArrowRight",
        SHIFT,
        "→",
        A::MovePane(D::Right),
        7,
        false,
    ),
    physical(PREFIX, "ArrowUp", SHIFT, "↑", A::MovePane(D::Up), 8, false),
    physical(
        PREFIX,
        "ArrowDown",
        SHIFT,
        "↓",
        A::MovePane(D::Down),
        9,
        false,
    ),
    physical(
        SIDEBAR | SESSIONS,
        "Escape",
        0,
        "Esc",
        A::LeaveSidebar,
        0,
        false,
    ),
    text(SIDEBAR, "/", A::OpenFinder, 5),
    physical(
        SIDEBAR | SESSIONS | FINDER | CHOOSER | DETAILS | THEME | RECOVERY | MENU,
        "ArrowUp",
        0,
        "↑",
        A::Navigate(N::Previous),
        10,
        true,
    ),
    physical(
        SIDEBAR | SESSIONS | FINDER | CHOOSER | DETAILS | THEME | RECOVERY | MENU,
        "ArrowDown",
        0,
        "↓",
        A::Navigate(N::Next),
        11,
        true,
    ),
    repeating(text(SIDEBAR | SESSIONS, "k", A::Navigate(N::Previous), 10)),
    repeating(text(SIDEBAR | SESSIONS, "j", A::Navigate(N::Next), 11)),
    physical(
        SIDEBAR | SESSIONS | FINDER | DETAILS | THEME | RECOVERY,
        "PageUp",
        0,
        "PgUp",
        A::Navigate(N::PagePrevious),
        35,
        true,
    ),
    physical(
        SIDEBAR | SESSIONS | FINDER | DETAILS | THEME | RECOVERY,
        "PageDown",
        0,
        "PgDn",
        A::Navigate(N::PageNext),
        36,
        true,
    ),
    physical(
        SIDEBAR | SESSIONS | CHOOSER | DETAILS,
        "Home",
        0,
        "Home",
        A::Navigate(N::First),
        33,
        true,
    ),
    physical(
        SIDEBAR | SESSIONS | CHOOSER | DETAILS,
        "End",
        0,
        "End",
        A::Navigate(N::Last),
        34,
        true,
    ),
    repeating(text(SIDEBAR | SESSIONS, "g", A::Navigate(N::First), 33)),
    repeating(text(SIDEBAR | SESSIONS, "G", A::Navigate(N::Last), 34)),
    selected(physical(
        SIDEBAR | SESSIONS,
        "ArrowLeft",
        0,
        "←",
        A::FoldSidebar,
        13,
        false,
    )),
    selected(physical(
        SIDEBAR | SESSIONS,
        "ArrowRight",
        0,
        "→",
        A::UnfoldSidebar,
        14,
        false,
    )),
    selected(physical(
        SIDEBAR | SESSIONS,
        "Space",
        0,
        "Space",
        A::ToggleFoldSidebar,
        15,
        false,
    )),
    selected(physical(
        SIDEBAR | SESSIONS,
        "Enter",
        0,
        "Enter",
        A::ActivateSelected,
        12,
        false,
    )),
    text(SIDEBAR | SESSIONS, "n", A::CreateWorkspace, 20),
    selected(text(SIDEBAR, "N", A::CreateTerminal, 21)),
    selected(text(SIDEBAR, "r", A::RenameSelected, 25)),
    selected(text(SIDEBAR, "x", A::CloseSelected, 26)),
    selected(physical(
        SIDEBAR,
        "Delete",
        0,
        "Del",
        A::CloseSelected,
        26,
        false,
    )),
    physical(
        CREATE
            | EDIT
            | CONFIRM
            | FINDER
            | SEARCH
            | CHOOSER
            | DETAILS
            | THEME
            | RECOVERY
            | IMAGE_VIEWER
            | MENU
            | LOCAL_PATH,
        "Escape",
        0,
        "Esc",
        A::Cancel,
        0,
        false,
    ),
    text(CONFIRM, "y", A::Submit, 1),
    text(CONFIRM, "Y", A::Submit, 1),
    text(CONFIRM, "n", A::Cancel, 0),
    text(CONFIRM, "N", A::Cancel, 0),
    physical(
        CONFIRM | CLIPBOARD_CONSENT | ROLE_CONSENT,
        "Enter",
        0,
        "Enter",
        A::ActivateChoice,
        2,
        false,
    ),
    physical(
        CONFIRM | CLIPBOARD_CONSENT | ROLE_CONSENT,
        "Tab",
        0,
        "Tab",
        A::CycleChoice,
        3,
        false,
    ),
    physical(
        CONFIRM | CLIPBOARD_CONSENT | ROLE_CONSENT,
        "Tab",
        SHIFT,
        "Tab",
        A::CycleChoice,
        3,
        false,
    ),
    physical(
        CONFIRM | CLIPBOARD_CONSENT | ROLE_CONSENT,
        "ArrowLeft",
        0,
        "←",
        A::CycleChoice,
        3,
        false,
    ),
    physical(
        CONFIRM | CLIPBOARD_CONSENT | ROLE_CONSENT,
        "ArrowRight",
        0,
        "→",
        A::CycleChoice,
        3,
        false,
    ),
    physical(
        CREATE | EDIT | FINDER | CHOOSER | THEME | RECOVERY | MENU,
        "Enter",
        0,
        "Enter",
        A::Submit,
        1,
        false,
    ),
    physical(
        LOCAL_PATH,
        "Enter",
        0,
        "Enter",
        A::Chat(ChatAction::ConfirmPath),
        1,
        false,
    ),
    physical(DETAILS, "Enter", 0, "Enter", A::Cancel, 0, false),
    text(CLIPBOARD_CONSENT, "n", A::DenyClipboard, 0),
    text(CLIPBOARD_CONSENT, "N", A::DenyClipboard, 0),
    text(CLIPBOARD_CONSENT, "y", A::AllowClipboard, 1),
    text(CLIPBOARD_CONSENT, "Y", A::AllowClipboard, 1),
    physical(
        CLIPBOARD_CONSENT,
        "Escape",
        0,
        "Esc",
        A::DenyClipboard,
        0,
        false,
    ),
    text(ROLE_CONSENT, "n", A::DenyRole, 0),
    text(ROLE_CONSENT, "N", A::DenyRole, 0),
    text(ROLE_CONSENT, "y", A::ApproveRole, 1),
    text(ROLE_CONSENT, "Y", A::ApproveRole, 1),
    physical(ROLE_CONSENT, "Escape", 0, "Esc", A::Cancel, 2, false),
    physical(
        ROLE_CONSENT,
        "ArrowUp",
        0,
        "↑",
        A::Navigate(N::Previous),
        3,
        false,
    ),
    physical(
        ROLE_CONSENT,
        "ArrowDown",
        0,
        "↓",
        A::Navigate(N::Next),
        3,
        false,
    ),
    physical(
        ROLE_CONSENT,
        "PageUp",
        0,
        "PgUp",
        A::History(H::PageUp),
        4,
        false,
    ),
    physical(
        ROLE_CONSENT,
        "PageDown",
        0,
        "PgDn",
        A::History(H::PageDown),
        4,
        false,
    ),
    physical(
        CHAT_ASSIGNMENT,
        "Enter",
        0,
        "Enter",
        A::Chat(ChatAction::Choose),
        0,
        false,
    ),
    physical(
        CHAT_ASSIGNMENT,
        "Escape",
        0,
        "Esc",
        A::Chat(ChatAction::Back),
        1,
        false,
    ),
    physical(
        CHAT_INVITE,
        "KeyI",
        ALT,
        "i",
        A::Chat(ChatAction::Choose),
        14,
        false,
    ),
    physical(
        CHAT_DROPDOWN,
        "Home",
        0,
        "Home",
        A::Navigate(N::First),
        8,
        true,
    ),
    physical(
        CHAT_DROPDOWN,
        "End",
        0,
        "End",
        A::Navigate(N::Last),
        8,
        true,
    ),
    physical(
        CHAT_DROPDOWN,
        "PageUp",
        0,
        "PgUp",
        A::Navigate(N::PagePrevious),
        9,
        true,
    ),
    physical(
        CHAT_DROPDOWN,
        "PageDown",
        0,
        "PgDn",
        A::Navigate(N::PageNext),
        9,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | SEARCH | THEME | RECOVERY | LOCAL_PATH,
        "Backspace",
        0,
        "Backspace",
        A::Edit(E::Backspace),
        40,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | SEARCH | THEME | RECOVERY | LOCAL_PATH,
        "KeyU",
        CTRL,
        "u",
        A::Edit(E::Clear),
        41,
        false,
    ),
    physical(CREATE, "Tab", 0, "Tab", A::CycleField, 10, false),
    physical(CREATE, "Tab", SHIFT, "Tab", A::CycleField, 10, false),
    physical(
        CREATE,
        "ArrowUp",
        0,
        "↑",
        A::Navigate(N::Previous),
        11,
        true,
    ),
    physical(CREATE, "ArrowDown", 0, "↓", A::Navigate(N::Next), 12, true),
    physical(
        CREATE,
        "PageUp",
        0,
        "PgUp",
        A::Navigate(N::PagePrevious),
        13,
        true,
    ),
    physical(
        CREATE,
        "PageDown",
        0,
        "PgDn",
        A::Navigate(N::PageNext),
        14,
        true,
    ),
    physical(FINDER | RECOVERY, "Tab", 0, "Tab", A::CycleView, 12, false),
    physical(
        FINDER | THEME | RECOVERY,
        "KeyP",
        CTRL,
        "p",
        A::Navigate(N::Previous),
        10,
        true,
    ),
    physical(
        FINDER | THEME | RECOVERY,
        "KeyN",
        CTRL,
        "n",
        A::Navigate(N::Next),
        11,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | THEME | RECOVERY | LOCAL_PATH,
        "ArrowLeft",
        0,
        "←",
        A::Edit(E::Left),
        30,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | THEME | RECOVERY | LOCAL_PATH,
        "ArrowRight",
        0,
        "→",
        A::Edit(E::Right),
        31,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | THEME | RECOVERY | LOCAL_PATH,
        "Home",
        0,
        "Home",
        A::Edit(E::Home),
        32,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | THEME | RECOVERY | LOCAL_PATH,
        "End",
        0,
        "End",
        A::Edit(E::End),
        33,
        true,
    ),
    physical(
        CREATE | EDIT | FINDER | THEME | RECOVERY | LOCAL_PATH,
        "Delete",
        0,
        "Del",
        A::Edit(E::Delete),
        42,
        true,
    ),
    physical(HISTORY, "ArrowUp", 0, "↑", A::History(H::LineUp), 10, true),
    physical(
        HISTORY,
        "ArrowDown",
        0,
        "↓",
        A::History(H::LineDown),
        11,
        true,
    ),
    physical(
        HISTORY,
        "PageUp",
        0,
        "PgUp",
        A::History(H::PageUp),
        12,
        true,
    ),
    physical(
        HISTORY,
        "PageDown",
        0,
        "PgDn",
        A::History(H::PageDown),
        13,
        true,
    ),
    physical(
        HISTORY,
        "PageUp",
        SHIFT,
        "PgUp",
        A::History(H::PageUp),
        12,
        true,
    ),
    physical(
        HISTORY,
        "PageDown",
        SHIFT,
        "PgDn",
        A::History(H::PageDown),
        13,
        true,
    ),
    physical(HISTORY, "Home", 0, "Home", A::History(H::Oldest), 14, false),
    physical(HISTORY, "Escape", 0, "Esc", A::History(H::Live), 0, false),
    physical(HISTORY, "Enter", 0, "Enter", A::History(H::Live), 0, false),
    physical(HISTORY, "End", 0, "End", A::History(H::Live), 0, false),
    physical(SEARCH, "Enter", 0, "Enter", A::NextMatch, 10, true),
    physical(SEARCH, "Enter", SHIFT, "Enter", A::PreviousMatch, 11, true),
    physical(RESIZE, "Enter", 0, "Enter", A::FinishResize, 0, false),
    physical(RESIZE, "Escape", 0, "Esc", A::FinishResize, 0, false),
    physical(
        RESIZE,
        "ArrowLeft",
        0,
        "←",
        A::Resize {
            direction: D::Left,
            cells: 1,
        },
        10,
        true,
    ),
    physical(
        RESIZE,
        "ArrowRight",
        0,
        "→",
        A::Resize {
            direction: D::Right,
            cells: 1,
        },
        11,
        true,
    ),
    physical(
        RESIZE,
        "ArrowUp",
        0,
        "↑",
        A::Resize {
            direction: D::Up,
            cells: 1,
        },
        12,
        true,
    ),
    physical(
        RESIZE,
        "ArrowDown",
        0,
        "↓",
        A::Resize {
            direction: D::Down,
            cells: 1,
        },
        13,
        true,
    ),
    physical(
        RESIZE,
        "ArrowLeft",
        SHIFT,
        "←",
        A::Resize {
            direction: D::Left,
            cells: 5,
        },
        20,
        true,
    ),
    physical(
        RESIZE,
        "ArrowRight",
        SHIFT,
        "→",
        A::Resize {
            direction: D::Right,
            cells: 5,
        },
        21,
        true,
    ),
    physical(
        RESIZE,
        "ArrowUp",
        SHIFT,
        "↑",
        A::Resize {
            direction: D::Up,
            cells: 5,
        },
        22,
        true,
    ),
    physical(
        RESIZE,
        "ArrowDown",
        SHIFT,
        "↓",
        A::Resize {
            direction: D::Down,
            cells: 5,
        },
        23,
        true,
    ),
];

const SHORTCUT_WORDS: usize = SHORTCUT_HINTS.len().div_ceil(64);

/// An exact stack-only snapshot of effective bindings for one local context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Availability {
    bits: [u64; BINDINGS.len().div_ceil(64)],
    shortcuts: [u64; SHORTCUT_WORDS],
}

impl Availability {
    /// Sample the same capability policy used by dispatch without allocating.
    pub fn new(context: Context, supported: impl Fn(Action) -> bool) -> Self {
        let mut result = Self {
            bits: [0; BINDINGS.len().div_ceil(64)],
            shortcuts: [0; SHORTCUT_WORDS],
        };
        for (index, binding) in BINDINGS.iter().enumerate() {
            if binding.available(context) && supported(binding.action) {
                result.bits[index / 64] |= 1 << (index % 64);
            }
        }
        for (index, shortcut) in SHORTCUT_HINTS.iter().enumerate() {
            if shortcut.contexts & context.mask() != 0 && supported(shortcut.action) {
                result.shortcuts[index / 64] |= 1 << (index % 64);
            }
        }
        result
    }

    /// Whether any effective binding in this snapshot executes the action.
    pub fn contains(&self, action: Action) -> bool {
        BINDINGS.iter().enumerate().any(|(index, binding)| {
            binding.action == action && self.bits[index / 64] & (1 << (index % 64)) != 0
        }) || SHORTCUT_HINTS.iter().enumerate().any(|(index, shortcut)| {
            shortcut.action == action && self.shortcuts[index / 64] & (1 << (index % 64)) != 0
        })
    }
}

fn supported_by_default(_action: Action) -> bool {
    true
}

/// Use the same capability predicate for dispatch and hints. It can inspect
/// the selected entity and actual backend support without inventing keymaps.
/// This predicate is the full policy, allowing callers to enable product actions
/// once they can really execute them.
pub fn bindings_with(
    context: Context,
    supported: impl Fn(Action) -> bool,
) -> impl Iterator<Item = &'static Binding> {
    BINDINGS
        .iter()
        .filter(move |binding| binding.available(context) && supported(binding.action))
}

/// Stateless lookup never consumes releases or executes repeat-unsafe actions.
/// The caller still owns held-key release routing and capture suppression; a
/// `None` in an owning local context is not permission to forward to a PTY.
pub fn lookup(context: Context, event: &KeyEvent) -> Option<Action> {
    lookup_with(context, event, supported_by_default)
}

pub fn lookup_with(
    context: Context,
    event: &KeyEvent,
    supported: impl Fn(Action) -> bool,
) -> Option<Action> {
    BINDINGS
        .iter()
        .find(|binding| {
            binding.available(context) && binding.matches(event) && supported(binding.action)
        })
        .map(|binding| binding.action)
}

/// One executable action and all of its available alternative chords.
#[derive(Clone, Debug)]
pub struct HintMember {
    pub action: Action,
    pub aliases: Vec<Chord<'static>>,
}

/// A presentation row retains every concrete action; dispatch never uses rows.
#[derive(Clone, Debug)]
pub struct Hint {
    pub members: Vec<HintMember>,
    pub description: &'static str,
    pub priority: u8,
    group: Option<usize>,
}

struct PresentationGroup {
    contexts: u32,
    actions: &'static [Action],
    description: &'static str,
    priority: Option<u8>,
}

// Membership and order are product policy, not label heuristics. A `None`
// priority inherits the lowest priority of the matching context bindings, so
// one shared group keeps each mode's ordering. A group with one surviving
// member uses that action's description so partial groups stay truthful; its
// priority still belongs to the group.
static PRESENTATION_GROUPS: &[PresentationGroup] = &[
    PresentationGroup {
        contexts: CREATE | EDIT | FINDER | THEME | RECOVERY,
        actions: &[A::Edit(EditAction::Left), A::Edit(EditAction::Right)],
        description: "move cursor",
        priority: Some(20),
    },
    PresentationGroup {
        contexts: CREATE | EDIT | FINDER | THEME | RECOVERY,
        actions: &[A::Edit(EditAction::Home), A::Edit(EditAction::End)],
        description: "jump to start/end",
        priority: Some(21),
    },
    PresentationGroup {
        contexts: CREATE | EDIT | FINDER | THEME | RECOVERY,
        actions: &[A::Edit(EditAction::Backspace), A::Edit(EditAction::Delete)],
        description: "erase",
        priority: Some(22),
    },
    PresentationGroup {
        contexts: CHAT_COMPOSER,
        actions: &[
            A::Chat(ChatAction::Edit(EditAction::Home)),
            A::Chat(ChatAction::Edit(EditAction::End)),
        ],
        description: "start/end of line",
        priority: Some(13),
    },
    PresentationGroup {
        contexts: CHAT_COMPOSER,
        actions: &[
            A::Chat(ChatAction::Edit(EditAction::Left)),
            A::Chat(ChatAction::Edit(EditAction::Right)),
        ],
        description: "move cursor",
        priority: Some(20),
    },
    PresentationGroup {
        contexts: CHAT_COMPOSER,
        actions: &[
            A::Chat(ChatAction::Edit(EditAction::Backspace)),
            A::Chat(ChatAction::Edit(EditAction::Delete)),
        ],
        description: "erase",
        priority: Some(23),
    },
    PresentationGroup {
        contexts: SIDEBAR,
        actions: &[A::LeaveSidebar, A::ToggleSidebar],
        description: "return to app",
        priority: Some(0),
    },
    PresentationGroup {
        contexts: SIDEBAR | SESSIONS,
        actions: &[A::FoldSidebar, A::UnfoldSidebar, A::ToggleFoldSidebar],
        description: "fold/unfold workspace",
        priority: Some(13),
    },
    PresentationGroup {
        contexts: ALL_CONTEXTS,
        actions: &[A::CreateWorkspace, A::CreateTerminal],
        description: "new workspace/window",
        priority: Some(20),
    },
    PresentationGroup {
        contexts: PREFIX,
        actions: &[
            A::FocusPane(D::Left),
            A::FocusPane(D::Right),
            A::FocusPane(D::Up),
            A::FocusPane(D::Down),
        ],
        description: "focus pane",
        priority: Some(2),
    },
    PresentationGroup {
        contexts: PREFIX,
        actions: &[
            A::MovePane(D::Left),
            A::MovePane(D::Right),
            A::MovePane(D::Up),
            A::MovePane(D::Down),
        ],
        description: "move pane",
        priority: Some(6),
    },
    PresentationGroup {
        contexts: RESIZE,
        actions: &[
            A::Resize {
                direction: D::Left,
                cells: 1,
            },
            A::Resize {
                direction: D::Right,
                cells: 1,
            },
            A::Resize {
                direction: D::Up,
                cells: 1,
            },
            A::Resize {
                direction: D::Down,
                cells: 1,
            },
        ],
        description: "resize by 1 cell",
        priority: Some(10),
    },
    PresentationGroup {
        contexts: RESIZE,
        actions: &[
            A::Resize {
                direction: D::Left,
                cells: 5,
            },
            A::Resize {
                direction: D::Right,
                cells: 5,
            },
            A::Resize {
                direction: D::Up,
                cells: 5,
            },
            A::Resize {
                direction: D::Down,
                cells: 5,
            },
        ],
        description: "resize by 5 cells",
        priority: Some(20),
    },
    PresentationGroup {
        contexts: CREATE,
        actions: &[A::Navigate(N::Previous), A::Navigate(N::Next)],
        description: "select path suggestion",
        priority: Some(11),
    },
    PresentationGroup {
        contexts: RECOVERY,
        actions: &[A::Navigate(N::Previous), A::Navigate(N::Next)],
        description: "select conversation",
        priority: Some(10),
    },
    PresentationGroup {
        contexts: SIDEBAR | SESSIONS | FINDER | CHOOSER | THEME,
        actions: &[A::Navigate(N::Previous), A::Navigate(N::Next)],
        description: "select item",
        priority: Some(10),
    },
    PresentationGroup {
        contexts: DETAILS,
        actions: &[A::Navigate(N::Previous), A::Navigate(N::Next)],
        description: "scroll details",
        priority: Some(10),
    },
    PresentationGroup {
        contexts: SIDEBAR | SESSIONS | CHOOSER | DETAILS,
        actions: &[A::Navigate(N::First), A::Navigate(N::Last)],
        description: "jump to start/end",
        priority: Some(33),
    },
    PresentationGroup {
        contexts: ALL_CONTEXTS,
        actions: &[
            A::Navigate(N::PagePrevious),
            A::History(H::PageUp),
            A::Navigate(N::PageNext),
            A::History(H::PageDown),
        ],
        description: "page up/down",
        priority: None,
    },
    PresentationGroup {
        contexts: PREFIX,
        actions: &[A::PreviousWorkspace, A::NextWorkspace],
        description: "switch workspace",
        priority: Some(16),
    },
    PresentationGroup {
        contexts: HISTORY,
        actions: &[A::History(H::LineUp), A::History(H::LineDown)],
        description: "scroll history",
        priority: Some(10),
    },
    PresentationGroup {
        contexts: SEARCH,
        actions: &[A::NextMatch, A::PreviousMatch],
        description: "find next/previous",
        priority: Some(10),
    },
];

/// Prefix shortcuts whose effective chord spans two keys. They are reachable
/// in pane contexts through `Ctrl-b` but are not direct key events there.
struct ShortcutHint {
    contexts: u32,
    action: Action,
    chord: Chord<'static>,
    description: &'static str,
    priority: u8,
}

static SHORTCUT_HINTS: &[ShortcutHint] = &[ShortcutHint {
    contexts: APPLICATION,
    action: A::ToggleZoom,
    chord: Chord {
        key: "Ctrl-b z",
        modifiers: &[],
    },
    description: "zoom pane",
    priority: 2,
}];

fn record_hint(
    hints: &mut Vec<Hint>,
    action: Action,
    chord: Chord<'static>,
    description: &'static str,
    priority: u8,
    group: Option<usize>,
) {
    let hint = if let Some(hint) = hints.iter_mut().find(|hint| {
        if let Some(group) = group {
            hint.group == Some(group)
        } else {
            hint.group.is_none() && hint.members.iter().any(|member| member.action == action)
        }
    }) {
        hint
    } else {
        hints.push(Hint {
            members: Vec::new(),
            description,
            priority,
            group,
        });
        hints.last_mut().unwrap()
    };
    if let Some(member) = hint
        .members
        .iter_mut()
        .find(|member| member.action == action)
    {
        if !member.aliases.contains(&chord) {
            member.aliases.push(chord);
        }
    } else {
        hint.members.push(HintMember {
            action,
            aliases: vec![chord],
        });
    }
}

#[cfg(test)]
pub fn hints(context: Context) -> Vec<Hint> {
    hints_with(context, supported_by_default)
}

pub fn hints_with(context: Context, supported: impl Fn(Action) -> bool) -> Vec<Hint> {
    let mut hints: Vec<Hint> = Vec::new();
    for binding in bindings_with(context, &supported).filter(|binding| binding.discoverable) {
        let group = PRESENTATION_GROUPS.iter().position(|group| {
            group.contexts & context.mask() != 0 && group.actions.contains(&binding.action)
        });
        let (description, priority) = group.map_or(
            (binding.action.description(context), binding.priority),
            |index| {
                let group = &PRESENTATION_GROUPS[index];
                let description = if context == Context::RecoveryDetails
                    && group.actions == [A::Navigate(N::Previous), A::Navigate(N::Next)]
                {
                    "scroll details"
                } else {
                    group.description
                };
                let priority = group.priority.unwrap_or_else(|| {
                    BINDINGS
                        .iter()
                        .filter(|candidate| {
                            candidate.available(context)
                                && group.actions.contains(&candidate.action)
                        })
                        .map(|candidate| candidate.priority)
                        .min()
                        .unwrap_or(binding.priority)
                });
                (description, priority)
            },
        );
        record_hint(
            &mut hints,
            binding.action,
            binding.chord,
            description,
            priority,
            group,
        );
    }
    for shortcut in SHORTCUT_HINTS
        .iter()
        .filter(|shortcut| shortcut.contexts & context.mask() != 0 && supported(shortcut.action))
    {
        record_hint(
            &mut hints,
            shortcut.action,
            shortcut.chord,
            shortcut.description,
            shortcut.priority,
            None,
        );
    }
    for hint in &mut hints {
        if let Some(index) = hint.group {
            let order = PRESENTATION_GROUPS[index].actions;
            hint.members
                .sort_by_key(|member| order.iter().position(|action| *action == member.action));
            if hint.members.len() == 1 {
                hint.description = hint.members[0].action.description(context);
            }
        }
    }
    hints.sort_by_key(|hint| hint.priority);
    hints
}

fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Product-selected key-hint text and exact keycap spans.
/// Prepared when bindings, capabilities or sidebar size change.
#[derive(Default)]
pub struct Guide {
    pub columns: u16,
    pub expanded: Vec<String>,
    pub expanded_roles: Vec<RoleSpan>,
}

/// Split description text at spaces and after slashes so slash-joined labels
/// can wrap without changing their wording or dropping the whole row.
fn description_words(line: &str) -> Box<dyn Iterator<Item = textwrap::core::Word<'_>> + '_> {
    let mut start = 0;
    let mut in_whitespace = false;
    let mut chars = line.char_indices();
    Box::new(std::iter::from_fn(move || {
        for (idx, ch) in chars.by_ref() {
            if in_whitespace && ch != ' ' {
                let word = textwrap::core::Word::from(&line[start..idx]);
                start = idx;
                in_whitespace = false;
                return Some(word);
            }
            if ch == '/' {
                let end = idx + ch.len_utf8();
                if !line[end..].starts_with(' ') {
                    let word = textwrap::core::Word::from(&line[start..end]);
                    start = end;
                    in_whitespace = false;
                    return Some(word);
                }
            }
            in_whitespace = ch == ' ';
        }
        if start < line.len() {
            let word = textwrap::core::Word::from(&line[start..]);
            start = line.len();
            return Some(word);
        }
        None
    }))
}

struct Body<'a> {
    hints: &'a [Hint],
    chords: Vec<ChordGroup>,
    minimum_key: usize,
    key_width: usize,
    description: usize,
}

impl<'a> Body<'a> {
    fn new(hints: &'a [Hint]) -> Self {
        let chords: Vec<_> = hints
            .iter()
            .map(|hint| {
                ChordGroup::new(
                    hint.members
                        .iter()
                        .map(|member| member.aliases.iter().copied()),
                )
            })
            .collect();
        let minimum_key = chords.iter().map(ChordGroup::min_width).max().unwrap_or(0);
        let key_width = chords.iter().map(ChordGroup::width).max().unwrap_or(0);
        let description = hints
            .iter()
            .map(|hint| width(hint.description))
            .max()
            .unwrap_or(0);
        Self {
            hints,
            chords,
            minimum_key,
            key_width,
            description,
        }
    }

    fn render(&self, columns: usize, max_rows: usize) -> (Vec<String>, Vec<RoleSpan>) {
        if columns < 4 || max_rows == 0 || self.hints.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let key_columns = if self.key_width + 2 + self.description <= columns {
            self.key_width
        } else {
            self.minimum_key.max(self.key_width.div_ceil(2))
        }
        .clamp(1, columns - 3);
        let description_columns = columns - key_columns - 2;
        let options = textwrap::Options::new(description_columns)
            .word_separator(textwrap::WordSeparator::Custom(description_words))
            .wrap_algorithm(textwrap::WrapAlgorithm::FirstFit)
            .word_splitter(textwrap::WordSplitter::NoHyphenation)
            .break_words(false);
        let mut rows = Vec::new();
        let mut roles = Vec::new();
        let mut omitted = 0;
        let mut last_group = None;
        for (hint, chords) in self.hints.iter().zip(&self.chords) {
            let Some(keys) = chords.wrap(key_columns) else {
                omitted += 1;
                continue;
            };
            let descriptions = textwrap::wrap(hint.description, &options);
            let count = keys.len().max(descriptions.len());
            if count > max_rows - rows.len()
                || descriptions
                    .iter()
                    .any(|line| width(line) > description_columns)
            {
                omitted += 1;
                continue;
            }
            last_group = Some((rows.len(), roles.len()));
            for line in 0..count {
                let mut row = String::with_capacity(columns);
                if let Some(keys) = keys.get(line) {
                    let x = key_columns - keys.width;
                    row.extend(std::iter::repeat_n(' ', x));
                    let mut push_span = |start: usize, end: usize, role| {
                        if start < end {
                            roles.push(RoleSpan {
                                rect: Rect {
                                    x: (x + start) as u16,
                                    y: rows.len() as u16,
                                    width: (end - start) as u16,
                                    height: 1,
                                },
                                role,
                            });
                        }
                    };
                    let mut end = 0;
                    for keycap in &keys.keycaps {
                        push_span(end, keycap.start, Role::Muted);
                        push_span(keycap.start, keycap.end, Role::Accent);
                        end = keycap.end;
                    }
                    push_span(end, keys.width, Role::Muted);
                    row.push_str(&keys.text);
                } else {
                    row.extend(std::iter::repeat_n(' ', key_columns));
                }
                row.push_str("  ");
                if let Some(description) = descriptions.get(line) {
                    row.push_str(description);
                }
                rows.push(row);
            }
        }
        if omitted > 0 {
            if rows.len() == max_rows
                && let Some((start, role_start)) = last_group
            {
                // Never leave half an explanation just to make room for overflow.
                rows.truncate(start);
                roles.truncate(role_start);
                omitted += 1;
            }
            let message = if rows.is_empty() {
                "Widen to see shortcuts".to_owned()
            } else {
                format!("… {omitted} more")
            };
            rows.push(bkpr_tui_framework::window::fit(&message, columns as u16));
        }
        (rows, roles)
    }
}

/// Fit the alias and description outline within the available popup width.
/// `max_rows` bounds text rows, excluding the shared popup frame.
pub fn render_with(
    context: Context,
    sidebar_columns: u16,
    max_columns: u16,
    max_rows: usize,
    supported: impl Fn(Action) -> bool,
    notice: Option<&str>,
) -> Guide {
    if max_columns == 0 || max_rows == 0 {
        return Guide::default();
    }
    let hints = hints_with(context, supported);
    render_hints(&hints, sidebar_columns, max_columns, max_rows, notice)
}

fn render_hints(
    hints: &[Hint],
    sidebar_columns: u16,
    max_columns: u16,
    max_rows: usize,
    notice: Option<&str>,
) -> Guide {
    if max_columns == 0 || max_rows == 0 {
        return Guide::default();
    }
    let body = Body::new(hints);
    let limit = max_columns.min(sidebar_columns.max(72));
    if limit < 4 {
        return Guide::default();
    }
    let natural = (body.key_width + 2 + body.description + 4)
        .max(usize::from(sidebar_columns))
        .min(usize::from(limit)) as u16;
    let inner_columns = usize::from(bkpr_tui_framework::popup::Layout::body_width(natural));
    // Reserve notice rows before laying out whole logical groups. A notice must
    // never force the caller to truncate a chord group or its explanation.
    let notice: Vec<_> = notice
        .filter(|_| natural >= 8)
        .map(|text| {
            textwrap::wrap(text, inner_columns)
                .into_iter()
                .take(max_rows)
                .collect()
        })
        .unwrap_or_default();
    let body_rows = max_rows - notice.len();
    let (mut expanded, mut expanded_roles) = body.render(inner_columns, body_rows);
    if expanded.is_empty() && body_rows > 0 {
        let message = if hints.is_empty() {
            "No configured shortcuts"
        } else {
            "Widen to see shortcuts"
        };
        expanded.push(bkpr_tui_framework::window::fit(
            message,
            inner_columns as u16,
        ));
    }
    let left = expanded
        .iter()
        .filter(|row| !row.trim().is_empty())
        .map(|row| row.len() - row.trim_start_matches(' ').len())
        .min()
        .unwrap_or(0);
    let outline = expanded
        .iter()
        .map(|row| width(row.trim_end()))
        .max()
        .unwrap_or(0)
        .saturating_sub(left);
    let notice_width = notice.iter().map(|line| width(line)).max().unwrap_or(0);
    let gutters = usize::from(natural) - inner_columns;
    let fitted = (outline.max(notice_width) + gutters)
        .max(usize::from(sidebar_columns))
        .min(usize::from(limit)) as u16;
    let columns = fitted.saturating_add(1).min(limit);
    let body_width = bkpr_tui_framework::popup::Layout::body_width(columns);
    let offset = usize::from(body_width.min(fitted.saturating_sub(gutters as u16)))
        .saturating_sub(outline)
        / 2;
    let indent = " ".repeat(offset);
    for row in &mut expanded {
        row.truncate(row.trim_end().len());
        row.replace_range(..left.min(row.len()), "");
        row.reserve(indent.len());
        row.insert_str(0, &indent);
    }
    for span in &mut expanded_roles {
        span.rect.x = span.rect.x.saturating_sub(left as u16) + offset as u16;
        span.rect.y += notice.len() as u16;
    }
    expanded.splice(0..0, notice.iter().map(|line| line.to_string()));
    Guide {
        columns,
        expanded,
        expanded_roles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(key: &str, text: &str, modifiers: u16, action: KeyAction) -> KeyEvent {
        KeyEvent {
            key: key.into(),
            text: text.into(),
            modifiers,
            action,
            unshifted_codepoint: 0,
        }
    }

    fn hint(
        action: Action,
        aliases: &[Chord<'static>],
        description: &'static str,
        priority: u8,
    ) -> Hint {
        Hint {
            members: vec![HintMember {
                action,
                aliases: aliases.to_vec(),
            }],
            description,
            priority,
            group: None,
        }
    }

    fn plain(key: &'static str) -> Chord<'static> {
        Chord {
            key,
            modifiers: &[],
        }
    }

    fn modified(key: &'static str, modifiers: &'static [&'static str]) -> Chord<'static> {
        Chord { key, modifiers }
    }

    fn advertised(context: Context) -> impl Iterator<Item = Action> {
        hints(context)
            .into_iter()
            .flat_map(|hint| hint.members.into_iter().map(|member| member.action))
    }

    fn keycaps(rows: &[String], spans: &[RoleSpan]) -> Vec<String> {
        styled_text(rows, spans, Role::Accent)
    }

    fn styled_text(rows: &[String], spans: &[RoleSpan], role: Role) -> Vec<String> {
        spans
            .iter()
            .filter(|span| span.role == role)
            .map(|span| {
                let mut column = 0;
                rows[usize::from(span.rect.y)]
                    .chars()
                    .filter(|character| {
                        let start = column;
                        column += unicode_width::UnicodeWidthChar::width(*character).unwrap_or(0);
                        start >= usize::from(span.rect.x)
                            && start < usize::from(span.rect.x + span.rect.width)
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn readline_keys_are_composer_only_and_do_not_take_send_or_focus_keys() {
        let without_edits = |action| !matches!(action, A::Chat(ChatAction::Edit(_)));
        for context in [Context::Chat, Context::ChatMention] {
            assert!(
                !advertised(context).any(|action| matches!(action, A::Chat(ChatAction::Edit(_))))
            );
            assert!(advertised(context).any(|action| action == A::Chat(ChatAction::Newline)));
            for (key, edit) in [
                ("KeyA", E::Home),
                ("KeyE", E::End),
                ("KeyW", E::DeletePreviousWord),
                ("KeyU", E::DeleteToLineStart),
                ("KeyK", E::DeleteToLineEnd),
            ] {
                let action = A::Chat(ChatAction::Edit(edit));
                let repeat = event(key, "", CTRL, KeyAction::Repeat);
                assert_eq!(lookup(context, &repeat), Some(action));
                assert!(!advertised(context).any(|shown| shown == action));
                assert_eq!(lookup_with(context, &repeat, without_edits), None);
                assert_eq!(
                    lookup(context, &event(key, "", CTRL, KeyAction::Release)),
                    None
                );
                assert_eq!(lookup(Context::ChatChannels, &repeat), None);
            }
            assert_eq!(
                lookup(context, &event("KeyE", "", ALT, KeyAction::Press)),
                Some(A::Chat(ChatAction::Manage))
            );
            assert_eq!(
                lookup(context, &event("Enter", "", SHIFT, KeyAction::Press)),
                Some(A::Chat(ChatAction::Newline))
            );
            assert_eq!(
                lookup(context, &event("KeyB", "", CTRL, KeyAction::Press)),
                Some(A::CommandPrefix)
            );
        }
        let enter = event("Enter", "", 0, KeyAction::Press);
        let tab = event("Tab", "", 0, KeyAction::Press);
        assert_eq!(
            lookup(Context::Chat, &enter),
            Some(A::Chat(ChatAction::Send))
        );
        assert_eq!(
            lookup(Context::Chat, &tab),
            Some(A::Chat(ChatAction::ChannelChooser))
        );
        assert_eq!(
            lookup(Context::ChatMention, &enter),
            Some(A::Chat(ChatAction::Choose))
        );
        assert_eq!(
            lookup(Context::ChatMention, &tab),
            Some(A::Chat(ChatAction::Choose))
        );
    }

    #[test]
    fn chord_punctuation_is_muted_but_literal_punctuation_keys_are_accented() {
        let mut group = hint(
            A::MovePane(D::Left),
            &[modified("←", &["Shift"]), modified("/", &["Shift"])],
            "move",
            0,
        );
        group.members.push(HintMember {
            action: A::MovePane(D::Right),
            aliases: vec![modified("→", &["Shift"])],
        });
        let guide = render_hints(&[group], 38, 120, 8, None);
        assert_eq!(
            keycaps(&guide.expanded, &guide.expanded_roles),
            ["Shift-", "←", "/", "→"]
        );
        assert_eq!(
            styled_text(&guide.expanded, &guide.expanded_roles, Role::Muted),
            ["(", "/", ", ", ")"]
        );
    }

    #[test]
    fn sidebar_fold_and_exit_groups_retain_each_concrete_binding() {
        let context = Context::Sidebar { selected: true };
        for (actions, keys) in [
            (
                &[A::LeaveSidebar, A::ToggleSidebar][..],
                vec![
                    event("Escape", "", 0, KeyAction::Press),
                    event("Space", "", CTRL, KeyAction::Press),
                ],
            ),
            (
                &[A::FoldSidebar, A::UnfoldSidebar, A::ToggleFoldSidebar][..],
                vec![
                    event("ArrowLeft", "", 0, KeyAction::Press),
                    event("ArrowRight", "", 0, KeyAction::Press),
                    event("Space", " ", 0, KeyAction::Press),
                ],
            ),
        ] {
            let rows = hints_with(context, |action| actions.contains(&action));
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0]
                    .members
                    .iter()
                    .map(|member| member.action)
                    .collect::<Vec<_>>(),
                actions
            );
            for (action, key) in actions.iter().zip(keys) {
                assert_eq!(lookup(context, &key), Some(*action));
            }
            let partial = hints_with(context, |action| action == actions[0]);
            assert_eq!(partial[0].members.len(), 1);
            assert_eq!(partial[0].members[0].action, actions[0]);
        }
    }

    #[test]
    fn every_physical_modifier_combination_has_structured_labels() {
        for modifiers in 0..16 {
            let binding = physical(PREFIX, "KeyA", modifiers, "a", A::SendPrefix, 0, false);
            assert_eq!(binding.chord.key, "a");
            assert_eq!(
                binding.chord.modifiers.len(),
                modifiers.count_ones() as usize
            );
            for (mask, label) in [(1, "Shift"), (2, "Ctrl"), (4, "Alt"), (8, "Super")] {
                assert_eq!(
                    binding.chord.modifiers.contains(&label),
                    modifiers & mask != 0
                );
            }
            assert!(binding.matches(&event("KeyA", "", modifiers | LOCKS, KeyAction::Press)));
        }
        let produced = text(PREFIX, "%", A::SplitHorizontal, 0);
        assert_eq!(produced.chord, plain("%"));
    }

    #[test]
    fn directional_rows_retain_each_action_and_dispatch_its_own_chord() {
        let context = Context::CommandPrefix;
        let rows = hints_with(context, |action| {
            matches!(action, A::FocusPane(_) | A::MovePane(_))
        });
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().map(|row| row.priority).collect::<Vec<_>>(),
            [2, 6]
        );
        for (row, shifted) in rows.iter().zip([false, true]) {
            assert_eq!(row.members.len(), 4);
            for (member, direction) in row.members.iter().zip([D::Left, D::Right, D::Up, D::Down]) {
                let expected = if shifted {
                    A::MovePane(direction)
                } else {
                    A::FocusPane(direction)
                };
                assert_eq!(member.action, expected);
                assert_eq!(member.aliases.len(), 1);
                assert_eq!(
                    member.aliases[0].modifiers,
                    if shifted { &["Shift"][..] } else { &[][..] }
                );
                assert_eq!(
                    lookup(
                        context,
                        &event(
                            direction.key(),
                            "",
                            if shifted { SHIFT } else { 0 },
                            KeyAction::Press
                        )
                    ),
                    Some(expected)
                );
            }
        }
        let guide = render_hints(&rows, 38, 120, 8, None);
        assert_eq!(
            guide.expanded.len(),
            2,
            "each direction family fits one compact row"
        );
        assert_eq!(
            keycaps(&guide.expanded, &guide.expanded_roles),
            ["←", "→", "↑", "↓", "Shift-", "←", "→", "↑", "↓"]
        );
    }

    #[test]
    fn unsupported_directions_leave_only_real_members_at_declared_priority() {
        let supported = |action| matches!(action, A::FocusPane(D::Right | D::Down));
        let rows = hints_with(Context::CommandPrefix, supported);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].priority, 2,
            "priority belongs to the group, not its first surviving binding"
        );
        assert_eq!(
            rows[0]
                .members
                .iter()
                .map(|member| member.action)
                .collect::<Vec<_>>(),
            [A::FocusPane(D::Right), A::FocusPane(D::Down)]
        );
        let guide = render_hints(&rows, 38, 120, 8, None);
        assert_eq!(guide.expanded.len(), 1);
        assert_eq!(keycaps(&guide.expanded, &guide.expanded_roles), ["→", "↓"]);
        for (direction, expected) in [
            (D::Left, None),
            (D::Right, Some(A::FocusPane(D::Right))),
            (D::Up, None),
            (D::Down, Some(A::FocusPane(D::Down))),
        ] {
            assert_eq!(
                lookup_with(
                    Context::CommandPrefix,
                    &event(direction.key(), "", 0, KeyAction::Press),
                    supported
                ),
                expected
            );
        }
        assert!(hints_with(Context::CommandPrefix, |_| false).is_empty());
    }

    #[test]
    fn grouped_actions_and_same_action_aliases_remain_distinct() {
        let rows = hints_with(Context::Sidebar { selected: true }, |action| {
            matches!(action, A::Navigate(N::Previous | N::Next))
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].members.len(), 2);
        assert_eq!(rows[0].members[0].aliases, [plain("↑"), plain("k")]);
        assert_eq!(rows[0].members[1].aliases, [plain("↓"), plain("j")]);
        let group = ChordGroup::new(
            rows[0]
                .members
                .iter()
                .map(|member| member.aliases.iter().copied()),
        );
        assert_eq!(group.wrap(group.width()).unwrap()[0].text, "↑/k, ↓/j");
        let aliases = hints_with(Context::CommandPrefix, |action| {
            action == A::SplitHorizontal
        });
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].members.len(), 1);
        assert_eq!(aliases[0].members[0].aliases, [plain("n"), plain("%")]);
        assert_eq!(
            lookup(
                Context::CommandPrefix,
                &event("Digit5", "%", SHIFT, KeyAction::Press)
            ),
            Some(A::SplitHorizontal)
        );
        assert_eq!(
            lookup(
                Context::CommandPrefix,
                &event("Digit5", "%", CTRL | SHIFT, KeyAction::Press)
            ),
            None
        );
    }

    #[test]
    fn resize_step_sizes_have_separate_complete_modifier_scopes() {
        let rows = hints_with(Context::Resize, |action| matches!(action, A::Resize { .. }));
        assert_eq!(rows.len(), 2);
        for (row, cells, modifiers) in [(&rows[0], 1, 0), (&rows[1], 5, SHIFT)] {
            assert_eq!(row.members.len(), 4);
            for (member, direction) in row.members.iter().zip([D::Left, D::Right, D::Up, D::Down]) {
                let expected = A::Resize { direction, cells };
                assert_eq!(member.action, expected);
                assert_eq!(
                    lookup(
                        Context::Resize,
                        &event(direction.key(), "", modifiers, KeyAction::Repeat)
                    ),
                    Some(expected)
                );
            }
        }
        let guide = render_hints(&rows, 38, 120, 8, None);
        assert!(guide.expanded.iter().any(|row| row.contains("Shift-(")));
        assert_eq!(
            keycaps(&guide.expanded, &guide.expanded_roles)
                .into_iter()
                .filter(|key| key != "Shift-")
                .collect::<Vec<_>>(),
            ["←", "→", "↑", "↓", "←", "→", "↑", "↓"]
        );
        for row in guide
            .expanded
            .iter()
            .skip_while(|row| !row.contains("Shift-"))
        {
            if row.chars().any(|key| "←→↑↓".contains(key)) {
                assert!(row.contains("Shift-"));
            }
        }
    }

    #[test]
    fn contextual_groups_preserve_every_available_alias_exactly_once() {
        for context in [
            Context::Application,
            Context::CommandPrefix,
            Context::Sidebar { selected: true },
            Context::Sidebar { selected: false },
            Context::Sessions,
            Context::Create,
            Context::Edit,
            Context::Confirmation,
            Context::Finder,
            Context::Chooser,
            Context::Details,
            Context::ClipboardConsent,
            Context::History,
            Context::Search,
            Context::Resize,
            Context::Theme,
        ] {
            let rows = hints(context);
            assert!(
                rows.windows(2)
                    .all(|pair| pair[0].priority <= pair[1].priority)
            );
            for binding in bindings_with(context, |_| true) {
                let members: Vec<_> = rows
                    .iter()
                    .flat_map(|row| &row.members)
                    .filter(|member| member.action == binding.action)
                    .collect();
                assert_eq!(members.len(), 1);
                assert!(members[0].aliases.contains(&binding.chord));
            }
            for row in &rows {
                if let Some(group) = row.group {
                    let declaration = &PRESENTATION_GROUPS[group];
                    if let Some(priority) = declaration.priority {
                        assert_eq!(row.priority, priority);
                    }
                    let positions: Vec<_> = row
                        .members
                        .iter()
                        .map(|member| {
                            declaration
                                .actions
                                .iter()
                                .position(|action| *action == member.action)
                                .unwrap()
                        })
                        .collect();
                    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
                }
            }
        }
    }

    #[test]
    fn paging_hints_share_one_row_across_modes() {
        use Context::*;
        let navigate = |context| {
            matches!(
                context,
                Usage
                    | Sidebar { .. }
                    | Sessions
                    | Finder
                    | Details
                    | Theme
                    | Recovery
                    | RecoveryDetails
                    | ChatDropdown
            )
        };
        let cases = [
            (Application, "Shift-(PgUp, PgDn)", 10),
            (Usage, "PgUp, PgDn", 3),
            (Sidebar { selected: true }, "PgUp, PgDn", 35),
            (Sidebar { selected: false }, "PgUp, PgDn", 35),
            (Sessions, "PgUp, PgDn", 35),
            (Finder, "PgUp, PgDn", 35),
            (Details, "PgUp, PgDn", 35),
            (Theme, "PgUp, PgDn", 35),
            (Recovery, "PgUp, PgDn", 35),
            (RecoveryDetails, "PgUp, PgDn", 35),
            (History, "PgUp/Shift-PgUp, PgDn/Shift-PgDn", 12),
            (RoleConsent, "PgUp, PgDn", 4),
            (Chat, "PgUp, PgDn", 6),
            (ChatChannels, "PgUp, PgDn", 6),
            (ChatMention, "PgUp, PgDn", 6),
            (ChatSlash, "PgUp, PgDn", 6),
            (ChatInvite, "PgUp, PgDn", 6),
            (ChatMembers, "PgUp, PgDn", 6),
            (ChatDropdown, "PgUp, PgDn", 9),
        ];
        for (context, keys, priority) in cases {
            let rows = hints(context);
            let paging: Vec<_> = rows
                .iter()
                .filter(|row| row.description == "page up/down")
                .collect();
            assert_eq!(paging.len(), 1, "{context:?}");
            let row = paging[0];
            assert_eq!(row.members.len(), 2, "{context:?}");
            assert_eq!(row.priority, priority, "{context:?}");
            let expected = if navigate(context) {
                [A::Navigate(N::PagePrevious), A::Navigate(N::PageNext)]
            } else {
                [A::History(H::PageUp), A::History(H::PageDown)]
            };
            assert_eq!(
                row.members
                    .iter()
                    .map(|member| member.action)
                    .collect::<Vec<_>>(),
                expected,
                "{context:?}"
            );
            let guide = render_hints(std::slice::from_ref(row), 120, 120, 8, None);
            assert_eq!(
                guide.expanded[0].trim(),
                format!("{keys}  page up/down"),
                "{context:?}"
            );
            let modifiers = if context == Application { SHIFT } else { 0 };
            assert_eq!(
                lookup(context, &event("PageUp", "", modifiers, KeyAction::Press)),
                Some(expected[0]),
                "{context:?}"
            );
            assert_eq!(
                lookup(context, &event("PageDown", "", modifiers, KeyAction::Press)),
                Some(expected[1]),
                "{context:?}"
            );
            if context == Application {
                for key in ["PageUp", "PageDown"] {
                    assert_eq!(
                        lookup(context, &event(key, "", 0, KeyAction::Press)),
                        None,
                        "Application paging requires Shift"
                    );
                }
            }
            if context == History {
                assert_eq!(
                    lookup(context, &event("PageUp", "", SHIFT, KeyAction::Press)),
                    Some(expected[0])
                );
                assert_eq!(
                    lookup(context, &event("PageDown", "", SHIFT, KeyAction::Press)),
                    Some(expected[1])
                );
            }
        }
    }

    #[test]
    fn workspace_and_terminal_creation_share_one_hint_row() {
        let selected = Context::Sidebar { selected: true };
        let rows = hints(selected);
        let creation: Vec<_> = rows
            .iter()
            .filter(|row| row.description == "new workspace/window")
            .collect();
        assert_eq!(creation.len(), 1);
        let row = creation[0];
        assert_eq!(row.members.len(), 2);
        assert_eq!(row.members[0].action, A::CreateWorkspace);
        assert_eq!(row.members[0].aliases, [plain("n")]);
        assert_eq!(row.members[1].action, A::CreateTerminal);
        assert_eq!(row.members[1].aliases, [plain("N")]);
        assert_eq!(row.priority, 20);
        let guide = render_hints(std::slice::from_ref(row), 38, 120, 8, None);
        assert_eq!(guide.expanded[0].trim(), "n, N  new workspace/window");
        assert_eq!(keycaps(&guide.expanded, &guide.expanded_roles), ["n", "N"]);
        assert_eq!(
            lookup(selected, &event("KeyN", "n", 0, KeyAction::Press)),
            Some(A::CreateWorkspace)
        );
        assert_eq!(
            lookup(selected, &event("KeyN", "N", SHIFT, KeyAction::Press)),
            Some(A::CreateTerminal)
        );
        for context in [Context::Sessions, Context::Sidebar { selected: false }] {
            let rows = hints(context);
            let creation: Vec<_> = rows
                .iter()
                .filter(|row| row.description == "new workspace")
                .collect();
            assert_eq!(creation.len(), 1, "{context:?}");
            let row = creation[0];
            assert_eq!(row.members.len(), 1, "{context:?}");
            assert_eq!(row.members[0].action, A::CreateWorkspace);
            assert_eq!(row.members[0].aliases, [plain("n")]);
            assert_eq!(row.priority, 20, "{context:?}");
            let guide = render_hints(std::slice::from_ref(row), 38, 120, 8, None);
            assert_eq!(guide.expanded[0].trim(), "n  new workspace", "{context:?}");
            assert_eq!(
                lookup(context, &event("KeyN", "n", 0, KeyAction::Press)),
                Some(A::CreateWorkspace)
            );
            assert_eq!(
                lookup(context, &event("KeyN", "N", SHIFT, KeyAction::Press)),
                None,
                "{context:?}"
            );
        }
    }

    #[test]
    fn shared_hint_groups_keep_group_priority_and_drop_filtered_members() {
        let sidebar = Context::Sidebar { selected: true };
        let paging = hints_with(sidebar, |action| action == A::Navigate(N::PageNext))
            .into_iter()
            .find(|row| row.description == "page down")
            .unwrap();
        assert_eq!(paging.members.len(), 1);
        assert_eq!(paging.members[0].action, A::Navigate(N::PageNext));
        assert_eq!(paging.members[0].aliases, [plain("PgDn")]);
        assert_eq!(paging.priority, 35);
        let guide = render_hints(std::slice::from_ref(&paging), 38, 120, 8, None);
        assert_eq!(guide.expanded[0].trim(), "PgDn  page down");

        let chat = hints_with(Context::Chat, |action| action == A::History(H::PageUp))
            .into_iter()
            .find(|row| row.description == "page up")
            .unwrap();
        assert_eq!(chat.members.len(), 1);
        assert_eq!(chat.members[0].action, A::History(H::PageUp));
        assert_eq!(chat.priority, 6);
        let guide = render_hints(std::slice::from_ref(&chat), 38, 120, 8, None);
        assert_eq!(guide.expanded[0].trim(), "PgUp  page up");

        let creation = hints_with(sidebar, |action| action == A::CreateTerminal)
            .into_iter()
            .find(|row| row.description == "new window")
            .unwrap();
        assert_eq!(creation.members.len(), 1);
        assert_eq!(creation.members[0].action, A::CreateTerminal);
        assert_eq!(creation.members[0].aliases, [plain("N")]);
        assert_eq!(creation.priority, 20);
        let guide = render_hints(std::slice::from_ref(&creation), 38, 120, 8, None);
        assert_eq!(guide.expanded[0].trim(), "N  new window");

        let workspace = hints_with(sidebar, |action| action == A::CreateWorkspace)
            .into_iter()
            .find(|row| row.description == "new workspace")
            .unwrap();
        assert_eq!(workspace.members.len(), 1);
        assert_eq!(workspace.priority, 20);
        let guide = render_hints(std::slice::from_ref(&workspace), 38, 120, 8, None);
        assert_eq!(guide.expanded[0].trim(), "n  new workspace");
    }

    #[test]
    fn creation_hint_remains_visible_in_narrow_plain_sidebar() {
        let context = Context::Sidebar { selected: true };
        let guide = render_with(context, 32, 32, 24, |_| true, None);
        let rows: Vec<_> = guide.expanded.iter().map(|row| row.trim()).collect();
        assert!(
            rows.iter().any(|row| row.ends_with("workspace/")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row.trim() == "window"), "{rows:?}");
    }

    fn wrapping_group() -> Hint {
        Hint {
            members: vec![
                HintMember {
                    action: A::FocusPane(D::Left),
                    aliases: vec![modified("LongKeyA", &["Ctrl"])],
                },
                HintMember {
                    action: A::FocusPane(D::Right),
                    aliases: vec![modified("LongKeyB", &["Ctrl"])],
                },
            ],
            description: "move input",
            priority: 0,
            group: None,
        }
    }

    #[test]
    fn narrow_groups_wrap_complete_chords_or_omit_the_whole_row() {
        let row = wrapping_group();
        let (lines, roles) = Body::new(std::slice::from_ref(&row)).render(30, 8);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            keycaps(&lines, &roles),
            ["Ctrl-", "LongKeyA", "Ctrl-", "LongKeyB"]
        );
        assert!(lines.iter().all(|line| width(line) <= 30));
        for (columns, max_rows) in [(30, 1), (16, 8)] {
            let (lines, roles) = Body::new(std::slice::from_ref(&row)).render(columns, max_rows);
            assert!(
                roles.is_empty(),
                "partial logical rows must not publish any executable chord"
            );
            assert_eq!(lines.len(), 1);
        }
    }

    #[test]
    fn notices_reserve_rows_before_whole_group_layout() {
        let hints = [wrapping_group()];
        let normal = render_hints(&hints, 34, 34, 2, None);
        assert_eq!(normal.expanded.len(), 2);
        assert!(!normal.expanded_roles.is_empty());
        let omitted = render_hints(&hints, 34, 34, 2, Some("pending"));
        assert_eq!(omitted.expanded.len(), 2);
        assert!(omitted.expanded[0].contains("pending"));
        assert!(
            omitted.expanded_roles.is_empty(),
            "notice cannot truncate a multiline group"
        );
        let complete = render_hints(&hints, 34, 34, 3, Some("pending"));
        assert_eq!(complete.expanded.len(), 3);
        assert!(complete.expanded_roles.iter().all(|span| span.rect.y >= 1));
        assert_eq!(
            keycaps(&complete.expanded, &complete.expanded_roles),
            ["Ctrl-", "LongKeyA", "Ctrl-", "LongKeyB"]
        );
        let notice_only = render_hints(&hints, 34, 34, 1, Some("pending"));
        assert_eq!(notice_only.expanded.len(), 1);
        assert!(notice_only.expanded[0].contains("pending"));
        assert!(notice_only.expanded_roles.is_empty());
    }

    #[test]
    fn keybind_popups_only_overflow_a_sidebar_when_given_room() {
        let hints = [
            hint(
                A::ActivateSelected,
                &[modified("a", &["Ctrl"]), plain("a")],
                "select",
                0,
            ),
            hint(A::ToggleSidebar, &[plain("b")], "open", 1),
        ];
        for sidebar_columns in [8, 20, 38] {
            let constrained = render_hints(&hints, sidebar_columns, sidebar_columns, 8, None);
            let wider_screen = render_hints(&hints, sidebar_columns, sidebar_columns + 40, 8, None);
            assert!(constrained.columns <= sidebar_columns);
            assert!(wider_screen.columns > sidebar_columns);
            assert!(
                wider_screen
                    .expanded
                    .iter()
                    .any(|row| row.ends_with("select"))
            );
        }
    }

    #[test]
    fn short_table_aligns_aliases_and_description_columns() {
        let hints = [
            hint(
                A::ActivateSelected,
                &[modified("a", &["Ctrl"]), plain("a")],
                "select",
                0,
            ),
            hint(A::ToggleSidebar, &[plain("b")], "open", 1),
        ];
        let guide = render_hints(&hints, 38, 120, 8, None);
        let endpoints: Vec<_> = (0..guide.expanded.len())
            .map(|row| {
                guide
                    .expanded_roles
                    .iter()
                    .filter(|span| usize::from(span.rect.y) == row)
                    .map(|span| span.rect.x + span.rect.width)
                    .max()
                    .unwrap()
            })
            .collect();
        assert!(endpoints.iter().all(|end| *end == endpoints[0]));
        for (row, hint) in hints.iter().enumerate() {
            assert_eq!(
                guide.expanded[row].find(hint.description),
                Some(usize::from(endpoints[row] + 2))
            );
        }
    }

    #[test]
    fn omitted_long_description_does_not_expand_the_visible_card() {
        let hints = [
            hint(A::Submit, &[plain("Enter")], "apply", 0),
            hint(
                A::RemovePaneFromLayout,
                &[plain("z")],
                "this complete explanation needs several wrapped rows to describe an operation without losing any of its important terminal process lifetime and layout ownership semantics",
                1,
            ),
        ];
        let guide = render_hints(&hints, 24, 120, 2, None);
        assert!(guide.expanded[0].contains("apply"));
        assert!(guide.expanded[1].contains("more"));
        assert_eq!(guide.expanded_roles.len(), 1);
    }

    #[test]
    fn owning_context_takes_precedence_over_sidebar_and_prefix() {
        let state = ContextState {
            modal: Some(ModalContext::Finder),
            prefix: true,
            sidebar: Some(true),
            history: true,
            searching: true,
            resizing: true,
            zoomed: true,
        };
        assert_eq!(state.context(), Context::Finder);
        assert_eq!(
            lookup(state.context(), &event("KeyN", "n", 0, KeyAction::Press)),
            None
        );
        let state = ContextState {
            modal: None,
            resizing: false,
            ..state
        };
        assert_eq!(state.context(), Context::CommandPrefix);
        assert_eq!(
            lookup(state.context(), &event("KeyN", "n", 0, KeyAction::Press)),
            Some(A::SplitHorizontal)
        );
        let sidebar = ContextState {
            prefix: false,
            searching: false,
            ..state
        };
        assert_eq!(sidebar.context(), Context::Sidebar { selected: true });
        let history = ContextState {
            sidebar: None,
            ..sidebar
        };
        assert_eq!(history.context(), Context::History);
        let zoomed = ContextState {
            history: false,
            ..history
        };
        assert_eq!(zoomed.context(), Context::Zoomed);
        assert_eq!(
            ContextState {
                zoomed: false,
                ..zoomed
            }
            .context(),
            Context::Application
        );
    }

    #[test]
    fn zoom_hints_and_escape_binding_follow_context() {
        let normal = hints(Context::Application);
        let toggle = normal
            .iter()
            .find(|hint| {
                hint.members
                    .iter()
                    .any(|member| member.action == A::ToggleZoom)
            })
            .expect("normal hints expose the zoom trigger");
        assert_eq!(toggle.description, "zoom pane");
        assert_eq!(toggle.priority, 2);
        assert_eq!(toggle.members[0].aliases, [plain("Ctrl-b z")]);
        assert!(!normal.iter().any(|hint| {
            hint.members
                .iter()
                .any(|member| member.action == A::ExitZoom)
        }));
        let normal_guide = render_hints(&normal, 38, 120, 8, None);
        assert!(
            normal_guide
                .expanded
                .iter()
                .any(|row| row.contains("Ctrl-b z") && row.contains("zoom pane")),
            "{:?}",
            normal_guide.expanded
        );
        assert!(
            !normal_guide
                .expanded
                .iter()
                .any(|row| row.contains("exit zoom"))
        );

        let zoomed = hints(Context::Zoomed);
        assert!(
            zoomed
                .windows(2)
                .all(|pair| pair[0].priority <= pair[1].priority)
        );
        let exit = zoomed
            .iter()
            .find(|hint| {
                hint.members
                    .iter()
                    .any(|member| member.action == A::ExitZoom)
            })
            .expect("zoomed hints expose Esc dismissal");
        assert_eq!(exit.description, "exit zoom");
        assert_eq!(exit.priority, 0);
        assert_eq!(exit.members[0].aliases, [plain("Esc")]);
        let toggle = zoomed
            .iter()
            .find(|hint| {
                hint.members
                    .iter()
                    .any(|member| member.action == A::ToggleZoom)
            })
            .expect("zoomed hints retain the zoom trigger");
        assert_eq!(toggle.members[0].aliases, [plain("Ctrl-b z")]);
        let zoomed_guide = render_hints(&zoomed, 38, 120, 8, None);
        assert!(
            zoomed_guide.expanded[0].trim_start().starts_with("Esc")
                && zoomed_guide.expanded[0].contains("exit zoom"),
            "{:?}",
            zoomed_guide.expanded
        );
        assert!(
            zoomed_guide
                .expanded
                .iter()
                .any(|row| row.contains("Ctrl-b z") && row.contains("zoom pane"))
        );

        let escape = event("Escape", "", 0, KeyAction::Press);
        assert_eq!(lookup(Context::Application, &escape), None);
        assert_eq!(lookup(Context::Zoomed, &escape), Some(A::ExitZoom));
        assert_eq!(lookup(Context::CommandPrefix, &escape), Some(A::Cancel));
        assert_eq!(
            lookup(Context::Sidebar { selected: true }, &escape),
            Some(A::LeaveSidebar)
        );
        assert_eq!(
            lookup(Context::Zoomed, &event("KeyB", "b", CTRL, KeyAction::Press)),
            Some(A::CommandPrefix)
        );
        assert_eq!(
            lookup(
                Context::Zoomed,
                &event("Space", " ", CTRL, KeyAction::Press)
            ),
            Some(A::ToggleSidebar)
        );
    }

    #[test]
    fn modifiers_and_key_lifecycles_do_not_trigger_spurious_actions() {
        let sidebar = Context::Sidebar { selected: true };
        assert_eq!(
            lookup_with(
                sidebar,
                &event("KeyN", "N", SHIFT, KeyAction::Press),
                |_| true
            ),
            Some(A::CreateTerminal)
        );
        assert_eq!(
            lookup(sidebar, &event("KeyN", "n", CTRL, KeyAction::Press)),
            None
        );
        assert_eq!(
            lookup(sidebar, &event("KeyN", "n", 8, KeyAction::Press)),
            None
        );
        assert_eq!(
            lookup(sidebar, &event("KeyN", "n", 0, KeyAction::Repeat)),
            None
        );
        assert_eq!(
            lookup(sidebar, &event("ArrowDown", "", 0, KeyAction::Repeat)),
            Some(A::Navigate(N::Next))
        );
        assert_eq!(
            lookup(sidebar, &event("ArrowDown", "", 0, KeyAction::Release)),
            None
        );
        assert_eq!(
            lookup(
                Context::Application,
                &event("KeyB", "b", CTRL | LOCKS, KeyAction::Press)
            ),
            Some(A::CommandPrefix)
        );
        assert_eq!(
            lookup(
                Context::CommandPrefix,
                &event("ArrowDown", "", 0, KeyAction::Repeat)
            ),
            None
        );
    }

    #[test]
    fn empty_sidebar_never_advertises_selection_actions() {
        let context = Context::Sidebar { selected: false };
        assert_eq!(
            lookup(context, &event("KeyR", "r", 0, KeyAction::Press)),
            None
        );
        assert!(!advertised(context).any(|action| matches!(
            action,
            A::CreateTerminal | A::RenameSelected | A::CloseSelected | A::ActivateSelected
        )));
        assert_eq!(
            lookup(context, &event("KeyN", "n", 0, KeyAction::Press)),
            Some(A::CreateWorkspace)
        );
    }

    #[test]
    fn session_roots_share_native_tree_navigation_without_header_cycling() {
        for (key, text, expected) in [
            ("ArrowUp", "", A::Navigate(N::Previous)),
            ("ArrowDown", "", A::Navigate(N::Next)),
            ("ArrowLeft", "", A::FoldSidebar),
            ("ArrowRight", "", A::UnfoldSidebar),
            ("Space", " ", A::ToggleFoldSidebar),
            ("Home", "", A::Navigate(N::First)),
            ("End", "", A::Navigate(N::Last)),
            ("PageUp", "", A::Navigate(N::PagePrevious)),
            ("PageDown", "", A::Navigate(N::PageNext)),
            ("Enter", "", A::ActivateSelected),
            ("KeyS", "S", A::EnterSessions),
        ] {
            let event = event(key, text, 0, KeyAction::Press);
            assert_eq!(lookup(Context::Sessions, &event), Some(expected));
            assert_eq!(
                lookup(Context::Sidebar { selected: true }, &event),
                Some(expected)
            );
        }
        let reconnect = event("KeyR", "R", SHIFT, KeyAction::Press);
        assert_eq!(
            lookup(Context::Sessions, &reconnect),
            Some(A::ReconnectSession)
        );
        assert_ne!(
            lookup(Context::Sidebar { selected: true }, &reconnect),
            Some(A::ReconnectSession)
        );
        assert_eq!(
            lookup(
                Context::CommandPrefix,
                &event("KeyS", "s", 0, KeyAction::Press)
            ),
            Some(A::StartHistory)
        );
    }

    #[test]
    fn availability_snapshot_tracks_policy_changes_and_renders_only_sampled_actions() {
        let ready = Availability::new(Context::Recovery, |_| true);
        let pending = Availability::new(Context::Recovery, |action| {
            !matches!(action, A::Submit | A::RefreshRecovery)
        });
        assert_ne!(ready, pending);
        assert!(ready.contains(A::Submit));
        assert!(!pending.contains(A::Submit));
        assert!(pending.contains(A::Cancel));
        let actions: Vec<_> = hints_with(Context::Recovery, |action| pending.contains(action))
            .into_iter()
            .flat_map(|hint| hint.members.into_iter().map(|member| member.action))
            .collect();
        assert!(!actions.contains(&A::Submit));
        assert!(!actions.contains(&A::RefreshRecovery));
        assert!(actions.contains(&A::Cancel));
        assert_eq!(
            lookup_with(
                Context::Recovery,
                &event("Enter", "", 0, KeyAction::Press),
                |action| pending.contains(action),
            ),
            None
        );
    }

    #[test]
    fn image_viewer_advertises_only_its_typed_dismissal() {
        assert_eq!(
            advertised(Context::ImageViewer).collect::<Vec<_>>(),
            [A::Cancel]
        );
        assert_eq!(
            lookup(
                Context::ImageViewer,
                &event("Escape", "", 0, KeyAction::Press)
            ),
            Some(A::Cancel)
        );
        for key in ["Enter", "ArrowUp", "Home"] {
            assert_eq!(
                lookup(Context::ImageViewer, &event(key, "", 0, KeyAction::Press)),
                None
            );
        }
    }

    #[test]
    fn recovery_details_advertise_scrolling_not_query_edits_or_selection() {
        let hints = hints(Context::RecoveryDetails);
        assert!(
            hints
                .iter()
                .any(|hint| hint.description == "scroll details")
        );
        assert!(
            !hints
                .iter()
                .any(|hint| hint.description == "select conversation")
        );
        for action in [E::Left, E::Right, E::Backspace, E::Delete, E::Clear] {
            assert!(!advertised(Context::RecoveryDetails).any(|item| item == A::Edit(action)));
        }
        assert_eq!(
            lookup(
                Context::RecoveryDetails,
                &event("Home", "", 0, KeyAction::Press)
            ),
            Some(A::Edit(E::Home))
        );
        assert_eq!(
            A::Edit(E::Home).description(Context::RecoveryDetails),
            "scroll to start"
        );
        assert_ne!(
            Availability::new(Context::Recovery, |_| true),
            Availability::new(Context::RecoveryDetails, |_| true)
        );
    }

    #[test]
    fn form_editing_does_not_leak_into_confirmation_or_cycle_on_repeat() {
        for context in [Context::Create, Context::Edit] {
            assert_eq!(
                lookup(context, &event("ArrowLeft", "", 0, KeyAction::Repeat)),
                Some(A::Edit(E::Left))
            );
            assert_eq!(
                lookup(context, &event("Delete", "", 0, KeyAction::Press)),
                Some(A::Edit(E::Delete))
            );
        }
        for modifiers in [0, SHIFT] {
            assert_eq!(
                lookup(
                    Context::Create,
                    &event("Tab", "", modifiers, KeyAction::Press)
                ),
                Some(A::CycleField)
            );
            assert_eq!(
                lookup(
                    Context::Create,
                    &event("Tab", "", modifiers, KeyAction::Repeat)
                ),
                None
            );
        }
        assert_eq!(
            lookup(Context::Edit, &event("Tab", "", 0, KeyAction::Press)),
            None
        );
        assert_eq!(
            lookup(
                Context::Confirmation,
                &event("Delete", "", 0, KeyAction::Press)
            ),
            None
        );
        assert_eq!(
            lookup(Context::Finder, &event("Tab", "", 0, KeyAction::Press)),
            Some(A::CycleView)
        );
    }

    #[test]
    fn readonly_picker_and_details_have_no_editing_bindings() {
        for context in [Context::Chooser, Context::Details] {
            assert!(
                !advertised(context).any(|action| matches!(action, A::Edit(_) | A::CycleField))
            );
            assert_eq!(
                lookup(context, &event("ArrowDown", "", 0, KeyAction::Repeat)),
                Some(A::Navigate(N::Next))
            );
            assert_eq!(
                lookup(context, &event("Home", "", 0, KeyAction::Repeat)),
                Some(A::Navigate(N::First))
            );
            assert_eq!(
                lookup(context, &event("Enter", "", 0, KeyAction::Repeat)),
                None
            );
            assert_eq!(
                lookup(context, &event("Escape", "", 0, KeyAction::Repeat)),
                None
            );
        }
        assert_eq!(
            lookup(Context::Chooser, &event("Enter", "", 0, KeyAction::Press)),
            Some(A::Submit)
        );
        assert_eq!(
            lookup(Context::Details, &event("Enter", "", 0, KeyAction::Press)),
            Some(A::Cancel)
        );
        assert_eq!(
            lookup(
                Context::Chooser,
                &event("PageDown", "", 0, KeyAction::Press)
            ),
            None
        );
        assert_eq!(
            lookup(
                Context::Details,
                &event("PageDown", "", 0, KeyAction::Repeat)
            ),
            Some(A::Navigate(N::PageNext))
        );
    }

    #[test]
    fn clipboard_consent_requires_an_explicit_action_or_button_activation() {
        let context = Context::ClipboardConsent;
        assert_eq!(
            lookup(context, &event("KeyY", "y", 0, KeyAction::Press)),
            Some(A::AllowClipboard)
        );
        assert_eq!(
            lookup(context, &event("KeyN", "n", 0, KeyAction::Press)),
            Some(A::DenyClipboard)
        );
        assert_eq!(
            lookup(context, &event("KeyY", "Y", SHIFT, KeyAction::Press)),
            Some(A::AllowClipboard)
        );
        assert_eq!(
            lookup(context, &event("KeyY", "y", 0, KeyAction::Repeat)),
            None
        );
        assert_eq!(
            lookup(context, &event("KeyY", "y", 0, KeyAction::Release)),
            None
        );
        assert_eq!(
            lookup(context, &event("KeyY", "y", CTRL, KeyAction::Press)),
            None
        );
        assert_eq!(
            lookup(context, &event("Enter", "", 0, KeyAction::Press)),
            Some(A::ActivateChoice)
        );
        assert_eq!(
            lookup(context, &event("Escape", "", 0, KeyAction::Press)),
            Some(A::DenyClipboard)
        );
        assert!(!advertised(context).any(|action| matches!(action, A::Submit | A::Cancel)));
    }

    #[test]
    fn backend_capabilities_gate_dispatch_and_advertising_together() {
        let context = Context::Sidebar { selected: true };
        let key = event("KeyN", "N", SHIFT, KeyAction::Press);
        assert_eq!(lookup(context, &key), Some(A::CreateTerminal));
        assert!(advertised(context).any(|action| action == A::CreateTerminal));
        let supported = |action| action != A::CreateTerminal;
        assert_eq!(lookup_with(context, &key, supported), None);
        assert!(
            !hints_with(context, supported)
                .iter()
                .flat_map(|hint| &hint.members)
                .any(|member| member.action == A::CreateTerminal)
        );
        assert_eq!(
            lookup_with(context, &key, |_| true),
            Some(A::CreateTerminal)
        );
        assert!(
            hints_with(context, |_| true)
                .iter()
                .flat_map(|hint| &hint.members)
                .any(|member| member.action == A::CreateTerminal)
        );
    }

    #[test]
    fn narrow_expanded_guide_keeps_the_complete_action_explanation() {
        let context = Context::CommandPrefix;
        let action = A::RemovePaneFromLayout;
        let guide = render_with(context, 38, 32, 8, |candidate| candidate == action, None);
        let visible = guide
            .expanded
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            visible.ends_with(action.description(context)),
            "the guide cut off the operation's lifetime semantics: {visible}"
        );
    }
    #[test]
    fn wrapped_aliases_keep_complete_keycaps_and_never_style_description_continuations() {
        let hint = hint(
            A::Edit(EditAction::Left),
            &[
                modified("Left", &["Ctrl"]),
                modified("h", &["Ctrl"]),
                plain("/"),
            ],
            "move the input cursor by a complete grapheme",
            0,
        );
        let (rows, spans) = Body::new(std::slice::from_ref(&hint)).render(24, 12);
        let keys: Vec<String> = spans
            .iter()
            .filter(|span| span.role == Role::Accent)
            .map(|span| {
                rows[span.rect.y as usize]
                    .chars()
                    .skip(span.rect.x as usize)
                    .take(span.rect.width as usize)
                    .collect()
            })
            .collect();
        assert_eq!(keys, ["Ctrl-Left", "Ctrl-h", "/"]);
        assert!(rows.iter().all(|row| width(row) <= 24));
        let (_, clipped) = Body::new(&[hint]).render(24, 1);
        assert!(
            clipped.is_empty(),
            "an incomplete action must not publish executable keycaps"
        );
    }
    #[test]
    fn popup_card_fits_every_small_viewport() {
        let contexts = [
            Context::Application,
            Context::CommandPrefix,
            Context::Sidebar { selected: true },
            Context::Sidebar { selected: false },
            Context::Sessions,
            Context::Create,
            Context::Edit,
            Context::Confirmation,
            Context::Finder,
            Context::Chooser,
            Context::Details,
            Context::ClipboardConsent,
            Context::History,
            Context::Search,
            Context::Resize,
        ];
        for context in contexts {
            for columns in 0..=100 {
                for max_rows in 0..=8 {
                    for guide in [
                        render_with(context, columns, columns, max_rows, |_| true, None),
                        render_with(
                            context,
                            columns,
                            columns,
                            max_rows,
                            |_| true,
                            Some("Operation pending; other panes remain interactive"),
                        ),
                    ] {
                        assert!(guide.expanded.len() <= max_rows);
                        assert!(guide.columns <= columns);
                        let body = bkpr_tui_framework::popup::Layout::body_width(guide.columns);
                        assert!(
                            guide
                                .expanded
                                .iter()
                                .all(|row| width(row) <= usize::from(body))
                        );
                        for span in &guide.expanded_roles {
                            assert!(usize::from(span.rect.y) < guide.expanded.len());
                            assert!(span.rect.x + span.rect.width <= body);
                        }
                    }
                }
            }
        }
    }
}
