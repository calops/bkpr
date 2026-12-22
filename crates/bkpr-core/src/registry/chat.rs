//! Workspace chat panes: layout membership only. Channels own their history,
//! membership and authority, and a chat pane keeps no workspace alive.
use super::*;

pub(super) const WINDOW_NAME: &str = "Chat";

pub(super) fn of<'a>(registry: &'a RegistrySnapshot, workspace: &str) -> Option<&'a ChatPaneInfo> {
    registry
        .chat_panes
        .iter()
        .find(|pane| pane.workspace_id == workspace)
}

/// Where agents can find the workspace chat, without its contents.
#[derive(Clone, Serialize)]
pub(super) struct Location {
    pane_id: String,
    window_id: String,
    window_revision: u64,
    /// The window's layout includes the pane.
    displayed: bool,
    /// The pane is the window's entire layout.
    alone: bool,
}

impl Location {
    pub(super) fn find(registry: &RegistrySnapshot, workspace: &Workspace) -> Option<Self> {
        let pane = of(registry, &workspace.id)?;
        let window = workspace
            .windows
            .iter()
            .find(|window| window.id == pane.window_id)?;
        let layout = window.layout.as_ref();
        Some(Self {
            pane_id: pane.id.clone(),
            window_id: window.id.clone(),
            window_revision: window.revision,
            displayed: layout.is_some_and(|layout| layout.contains(&pane.id)),
            alone: matches!(layout, Some(LayoutNode::Chat { .. })),
        })
    }
}

/// Whether only the workspace chat still belongs to this window.
pub(super) fn sole_member(registry: &RegistrySnapshot, workspace: &str, window: &str) -> bool {
    of(registry, workspace).is_some_and(|pane| pane.window_id == window)
        && !executes(registry, workspace, Some(window))
}

/// Whether a terminal or graphical pane belongs to this workspace or window.
pub(super) fn executes(registry: &RegistrySnapshot, workspace: &str, window: Option<&str>) -> bool {
    registry.panes.iter().any(|pane| {
        pane.workspace_id.as_deref() == Some(workspace)
            && window.is_none_or(|id| pane.window_id.as_deref() == Some(id))
    }) || registry
        .graphical_panes
        .iter()
        .any(|pane| pane.workspace_id == workspace && window.is_none_or(|id| pane.window_id == id))
}

/// Give every workspace of an older record its first chat pane.
pub(super) fn provision_all(registry: &mut RegistrySnapshot) -> Result<()> {
    for workspace in &mut registry.workspaces {
        let pane = add_window(workspace, unplaced(&workspace.id))?;
        registry.chat_panes.push(pane);
    }
    Ok(())
}

/// Remove every chat pane, leaving other content exactly as it was.
pub(super) fn strip(registry: &mut RegistrySnapshot) {
    let chats: BTreeMap<_, _> = std::mem::take(&mut registry.chat_panes)
        .into_iter()
        .map(|pane| (pane.window_id, pane.id))
        .collect();
    let occupied: BTreeSet<_> = registry
        .panes
        .iter()
        .filter_map(|pane| pane.window_id.as_ref())
        .chain(registry.graphical_panes.iter().map(|pane| &pane.window_id))
        .collect();
    for workspace in &mut registry.workspaces {
        workspace.windows.retain_mut(|window| {
            let Some(chat) = chats.get(&window.id) else {
                return true;
            };
            window.layout = window
                .layout
                .take()
                .and_then(|layout| remove_layout_pane(layout, chat));
            occupied.contains(&window.id)
        });
    }
}

/// Add a chat window ahead of the workspace's other windows. The workspace must
/// not already have a chat pane.
pub(super) fn provision(registry: &mut RegistrySnapshot, workspace: &str) -> Result<()> {
    place_in_window(registry, unplaced(workspace))
}

/// A new pane identity awaiting its window.
fn unplaced(workspace: &str) -> ChatPaneInfo {
    ChatPaneInfo {
        id: Uuid::new_v4().to_string(),
        workspace_id: workspace.to_owned(),
        window_id: String::new(),
    }
}

/// Retire the workspace once nothing but its chat remains. Returns whether it closed.
pub(super) fn retire_workspace(registry: &mut RegistrySnapshot, workspace: &str) -> bool {
    let Some(entry) = registry
        .workspaces
        .iter()
        .find(|entry| entry.id == workspace)
    else {
        return false;
    };
    if executes(registry, workspace, None)
        || entry
            .windows
            .iter()
            .any(|window| !sole_member(registry, workspace, &window.id))
    {
        return false;
    }
    registry.workspaces.retain(|entry| entry.id != workspace);
    registry
        .chat_panes
        .retain(|pane| pane.workspace_id != workspace);
    true
}

pub(super) fn validate(
    registry: &RegistrySnapshot,
    taken: impl Fn(&str) -> bool,
    owns_window: impl Fn(&str, &str) -> bool,
) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut workspaces = BTreeSet::new();
    for pane in &registry.chat_panes {
        ensure!(
            Uuid::parse_str(&pane.id).is_ok() && !taken(&pane.id) && ids.insert(&pane.id),
            "invalid or duplicate chat pane id"
        );
        ensure!(
            workspaces.insert(&pane.workspace_id),
            "workspace has more than one chat pane"
        );
        ensure!(
            owns_window(&pane.workspace_id, &pane.window_id),
            "unknown chat window"
        );
    }
    Ok(())
}

/// Who asked for a change, as far as the workspace chat is concerned.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Author {
    /// The user, admitted for this request.
    User,
    /// A managed agent using its control grant.
    Agent,
    /// Nobody checked, because the request didn't affect a chat when it arrived.
    Unverified,
}

impl Author {
    fn authorize(self) -> Result<()> {
        match self {
            Self::User => Ok(()),
            Self::Agent => bail!(
                "opening, moving, hiding or closing the workspace chat requires user authority"
            ),
            Self::Unverified => {
                bail!("the workspace chat changed while this request was starting; retry it")
            }
        }
    }
}

fn in_window<'a>(registry: &'a RegistrySnapshot, window: &str) -> Option<&'a ChatPaneInfo> {
    registry
        .chat_panes
        .iter()
        .find(|pane| pane.window_id == window)
}

/// Whether a layout replacement would hide a displayed chat or show a hidden one.
fn changes_visibility(
    registry: &RegistrySnapshot,
    window: &str,
    keeps: impl Fn(&str) -> bool,
) -> bool {
    in_window(registry, window).is_some_and(|pane| {
        let shown = registry
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.windows)
            .find(|entry| entry.id == window)
            .and_then(|entry| entry.layout.as_ref())
            .is_some_and(|layout| layout.contains(&pane.id));
        shown != keeps(&pane.id)
    })
}

/// Refuse a layout replacement that changes whether the chat is displayed,
/// unless its author can see the chat and speaks for the user.
pub(super) fn guard_layout(
    registry: &RegistrySnapshot,
    support: wire::ReplySupport,
    author: Author,
    window: &str,
    keeps: impl Fn(&str) -> bool,
) -> Result<()> {
    if !changes_visibility(registry, window, keeps) {
        return Ok(());
    }
    ensure!(
        support.chat_panes,
        "this window holds the workspace chat; changing its layout requires a chat-pane-capable client"
    );
    author.authorize()
}

/// Refuse to close a window whose chat the author can't see or can't close.
pub(super) fn guard_close(
    registry: &RegistrySnapshot,
    support: wire::ReplySupport,
    author: Author,
    window: &str,
) -> Result<()> {
    if in_window(registry, window).is_none() {
        return Ok(());
    }
    ensure!(
        support.chat_panes,
        "this window holds the workspace chat; closing it requires a chat-pane-capable client"
    );
    author.authorize()
}

fn place_in_window(registry: &mut RegistrySnapshot, pane: ChatPaneInfo) -> Result<()> {
    let workspace = registry
        .workspaces
        .iter_mut()
        .find(|entry| entry.id == pane.workspace_id)
        .context("unknown workspace")?;
    let pane = add_window(workspace, pane)?;
    registry.chat_panes.push(pane);
    Ok(())
}

fn add_window(workspace: &mut Workspace, mut pane: ChatPaneInfo) -> Result<ChatPaneInfo> {
    let name = available_name(
        None,
        WINDOW_NAME,
        workspace.windows.iter().map(|window| window.name.as_str()),
    )?;
    pane.window_id = Uuid::new_v4().to_string();
    workspace.windows.insert(
        0,
        Window {
            id: pane.window_id.clone(),
            name,
            revision: 1,
            layout: Some(LayoutNode::Chat {
                pane_id: pane.id.clone(),
            }),
        },
    );
    Ok(pane)
}

/// Take the pane out of its layout and window, dropping a window it leaves empty.
fn detach(registry: &mut RegistrySnapshot, pane: &ChatPaneInfo) -> Result<()> {
    registry.chat_panes.retain(|entry| entry.id != pane.id);
    let occupied = executes(registry, &pane.workspace_id, Some(&pane.window_id));
    let workspace = registry
        .workspaces
        .iter_mut()
        .find(|entry| entry.id == pane.workspace_id)
        .context("unknown workspace")?;
    if occupied {
        let window = workspace
            .windows
            .iter_mut()
            .find(|window| window.id == pane.window_id)
            .context("unknown window")?;
        window.layout = window
            .layout
            .take()
            .and_then(|layout| remove_layout_pane(layout, &pane.id));
        window.revision = next_revision(window.revision)?;
    } else {
        workspace
            .windows
            .retain(|window| window.id != pane.window_id);
    }
    workspace.revision = next_revision(workspace.revision)?;
    Ok(())
}

/// Whether the pane is already where `placement` wants it.
fn settled(registry: &RegistrySnapshot, id: &str, placement: &ChatPlacement) -> bool {
    let Some(location) = registry
        .workspaces
        .iter()
        .find(|workspace| workspace.id == id)
        .and_then(|workspace| Location::find(registry, workspace))
    else {
        return false;
    };
    match placement {
        ChatPlacement::Current => location.displayed,
        ChatPlacement::Window => location.alone,
        ChatPlacement::Beside { .. } => false,
    }
}

pub(super) fn open(
    registry: &mut RegistrySnapshot,
    id: &str,
    placement: ChatPlacement,
) -> Result<()> {
    let current = of(registry, id).cloned();
    if let ChatPlacement::Beside {
        window_id,
        expected_revision,
        split,
    } = placement
    {
        ensure!(
            (1..1000).contains(&split.ratio),
            "split ratio must be 1..999 thousandths"
        );
        let target = find_window(registry, id, &window_id)?;
        ensure!(
            target.revision == expected_revision,
            "stale window revision for {window_id}: current {}",
            target.revision
        );
        ensure!(
            current.as_ref().is_none_or(|pane| pane.id != split.pane_id)
                && target
                    .layout
                    .as_ref()
                    .is_some_and(|layout| layout.contains(&split.pane_id)),
            "split target is not another leaf of the target window"
        );
        let mut pane = match current {
            Some(pane) => {
                detach(registry, &pane)?;
                pane
            }
            None => unplaced(id),
        };
        let workspace = registry
            .workspaces
            .iter_mut()
            .find(|entry| entry.id == id)
            .context("unknown workspace")?;
        let window = workspace
            .windows
            .iter_mut()
            .find(|window| window.id == window_id)
            .context("unknown window")?;
        graphical::split_leaf(
            window.layout.as_mut().context("window has no layout")?,
            &split,
            LayoutNode::Chat {
                pane_id: pane.id.clone(),
            },
        )?;
        window.revision = next_revision(window.revision)?;
        workspace.revision = next_revision(workspace.revision)?;
        pane.window_id = window_id;
        registry.chat_panes.push(pane);
        return Ok(());
    }
    let pane = match current {
        Some(pane) => {
            detach(registry, &pane)?;
            pane
        }
        None => unplaced(id),
    };
    place_in_window(registry, pane)?;
    let workspace = registry
        .workspaces
        .iter_mut()
        .find(|entry| entry.id == id)
        .context("unknown workspace")?;
    workspace.revision = next_revision(workspace.revision)?;
    Ok(())
}

impl Registry {
    /// Settle who is asking before any lock is held. Only requests that affect a
    /// chat pay for `admit`; the guards recheck the result against the snapshot
    /// they change.
    pub(super) fn chat_author(
        &self,
        operation: &Operation,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<Author> {
        if !self.affects_chat(operation) {
            return Ok(Author::Unverified);
        }
        admit()?;
        Ok(Author::User)
    }

    fn affects_chat(&self, operation: &Operation) -> bool {
        let state = self.inner.state.lock().unwrap();
        let registry = &state.record.registry;
        match operation {
            Operation::ChatOpen { .. } => true,
            Operation::PaneTerminate { pane_id } => {
                registry.chat_panes.iter().any(|pane| pane.id == *pane_id)
            }
            Operation::WindowClose { window_id, .. } => in_window(registry, window_id).is_some(),
            Operation::LayoutUpdate {
                window_id, layout, ..
            } => changes_visibility(registry, window_id, |chat| {
                layout.as_ref().is_some_and(|layout| layout.contains(chat))
            }),
            Operation::PaneSpawn {
                window_id: Some(window_id),
                layout,
                ..
            } => changes_visibility(registry, window_id, |chat| {
                layout
                    .as_ref()
                    .is_some_and(|layout| spawn_layout_keeps(layout, chat))
            }),
            _ => false,
        }
    }

    pub(super) fn open_chat(
        &self,
        workspace: &str,
        placement: ChatPlacement,
        author: Author,
    ) -> Result<Value> {
        author.authorize()?;
        let mut pane = None;
        let registry = self.mutate_record_if(Some(workspace), None, |record| {
            let registry = &mut record.registry;
            let changed = !settled(registry, workspace, &placement);
            if changed {
                open(registry, workspace, placement)?;
            }
            pane = of(registry, workspace).cloned();
            Ok(changed)
        })?;
        let pane = pane.context("workspace has no chat pane")?;
        Ok(json!({
            "registry": registry,
            "pane_id": pane.id,
            "workspace_id": pane.workspace_id,
            "window_id": pane.window_id,
        }))
    }

    /// Close the chat view, or return `None` when `id` isn't a chat pane.
    pub(super) fn close_chat(
        &self,
        id: &str,
        support: wire::ReplySupport,
        author: Author,
    ) -> Result<Option<Value>> {
        let _transaction = self.inner.transaction.lock().unwrap();
        let (mut next, pane) = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            let Some(pane) = state
                .record
                .registry
                .chat_panes
                .iter()
                .find(|pane| pane.id == id)
                .cloned()
            else {
                return Ok(None);
            };
            ensure!(
                support.chat_panes,
                "closing the workspace chat requires a chat-pane-capable client"
            );
            author.authorize()?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            workspace_available(&state, &pane.workspace_id)?;
            window_available(&state, &pane.window_id)?;
            (state.record.clone(), pane)
        };
        detach(&mut next.registry, &pane)?;
        let retired = retire_workspace(&mut next.registry, &pane.workspace_id);
        if retired {
            ensure!(
                !workspace_creation_pending(&self.inner.state.lock().unwrap()),
                "session busy: workspace creation in progress"
            );
        }
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        let registry = commit_projected(
            &self.inner,
            next,
            |_| {
                if retired {
                    self.inner.channels.retire_workspace();
                }
            },
            registry_snapshot,
        )?;
        drop(_transaction);
        self.notify_session_end();
        Ok(Some(json!({
            "registry": registry,
            "pane_id": pane.id,
            "workspace_id": pane.workspace_id,
            "window_id": pane.window_id,
        })))
    }
}
