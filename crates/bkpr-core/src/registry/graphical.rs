use super::*;
use std::os::unix::{fs::FileTypeExt, net::SocketAddr};

const MAX_GRAPHICAL_PANES: usize = 128;

pub(super) struct ExternalSource {
    path: Arc<Path>,
    stamp: SocketStamp,
}

#[derive(PartialEq, Eq)]
struct SocketStamp {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

impl ExternalSource {
    fn register(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "external RFB socket must be an absolute owner-host path"
        );
        let name = path
            .file_name()
            .context("missing external RFB socket name")?;
        let parent = path
            .parent()
            .context("missing external RFB socket parent")?;
        let path = fs::canonicalize(parent)
            .context("resolve external RFB socket parent")?
            .join(name);
        SocketAddr::from_pathname(&path).context("invalid external RFB socket path")?;
        let stamp = SocketStamp::read(&path)?;
        Ok(Self {
            path: Arc::from(path),
            stamp,
        })
    }
}

impl SocketStamp {
    fn read(path: &Path) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let parent = fs::symlink_metadata(path.parent().expect("registered path has a parent"))
            .context("read external RFB socket parent")?;
        ensure!(
            parent.is_dir() && parent.uid() == uid && parent.mode() & 0o077 == 0,
            "external RFB socket parent must be private and current-user-owned"
        );
        let socket = fs::symlink_metadata(path).context("read external RFB socket")?;
        ensure!(
            socket.file_type().is_socket()
                && socket.uid() == uid
                && socket.mode() & 0o077 == 0
                && socket.nlink() == 1,
            "external RFB socket must be private, current-user-owned, and not a link"
        );
        Ok(Self {
            device: socket.dev(),
            inode: socket.ino(),
            changed: (socket.ctime(), socket.ctime_nsec()),
        })
    }
}

impl Registry {
    pub(super) fn attach_external_graphical(
        &self,
        spec: GraphicalAttachSpec,
        client: Option<&sessions::ClientLease>,
    ) -> Result<Value> {
        let GraphicalAttachSpec {
            placement,
            title,
            socket,
        } = spec;
        ensure!(
            placement.session_instance_id == self.inner.session.session_instance_id,
            "graphical target belongs to another session runtime"
        );
        valid_name(&title)?;
        let source = ExternalSource::register(&socket)?;
        self.register_graphical(placement, title, source, client)
    }

    fn register_graphical(
        &self,
        placement: GraphicalPlacement,
        title: String,
        source: ExternalSource,
        client: Option<&sessions::ClientLease>,
    ) -> Result<Value> {
        let GraphicalPlacement {
            workspace_id,
            window_id,
            expected_revision,
            split,
            ..
        } = placement;
        let _transaction = self.inner.transaction.lock().unwrap();
        let mut next = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            if let Some(client) = client {
                client.ensure_active()?;
            }
            workspace_available(&state, &workspace_id)?;
            window_available(&state, &window_id)?;
            ensure!(
                state.graphical_sources.len() < MAX_GRAPHICAL_PANES,
                "graphical pane capacity reached"
            );
            state.record.clone()
        };
        let pane_id = Uuid::new_v4().to_string();
        let generation = next_revision(next.registry.revision)?;
        let owner = next
            .registry
            .workspaces
            .iter_mut()
            .find(|w| w.id == workspace_id)
            .context("unknown workspace")?;
        let window = window(owner, &window_id, expected_revision)?;
        let leaf = LayoutNode::Graphical {
            pane_id: pane_id.clone(),
        };
        match (window.layout.as_mut(), split) {
            (None, None) => window.layout = Some(leaf),
            (Some(layout), Some(split)) => {
                ensure!(
                    (1..1000).contains(&split.ratio),
                    "split ratio must be 1..999 thousandths"
                );
                let target = find_leaf(layout, &split.pane_id)
                    .context("split target is not a leaf of the owning window")?;
                let first = match target {
                    LayoutNode::Leaf { pane_id } => LayoutNode::Leaf {
                        pane_id: std::mem::take(pane_id),
                    },
                    LayoutNode::Graphical { pane_id } => LayoutNode::Graphical {
                        pane_id: std::mem::take(pane_id),
                    },
                    LayoutNode::Split { .. } => unreachable!("find_leaf returns only leaves"),
                };
                *target = LayoutNode::Split {
                    axis: split.axis,
                    ratio: split.ratio,
                    first: Box::new(first),
                    second: Box::new(leaf),
                };
            }
            _ => bail!("select a split target exactly when the owning window has a layout"),
        }
        window.revision = next_revision(window.revision)?;
        owner.revision = next_revision(owner.revision)?;
        next.registry.revision = generation;
        next.registry.graphical_panes.push(GraphicalPaneInfo {
            id: pane_id.clone(),
            workspace_id,
            window_id,
            title,
            source: GraphicalSourceIdentity {
                id: Uuid::new_v4().to_string(),
                generation,
            },
        });
        validate_record(&next)?;
        let source = Arc::new(source);
        commit_projected(
            &self.inner,
            next,
            |state| {
                state.graphical_sources.insert(pane_id.clone(), source);
            },
            |state| json!({"registry": registry_snapshot(state), "pane_id": pane_id}),
        )
    }

    /// Resolve a live external registration on this trusted backend.
    ///
    /// Checks the exact session runtime, pane, source and generation, and rejects
    /// removed or replaced sockets. The returned host-local locator is not a
    /// viewer grant or an open connection. A transport must separately authorize
    /// access and verify the source at connection admission.
    pub fn external_graphical_socket(
        &self,
        session_instance_id: &str,
        pane_id: &str,
        identity: &GraphicalSourceIdentity,
    ) -> Result<Arc<Path>> {
        ensure!(
            session_instance_id == self.inner.session.session_instance_id,
            "graphical source belongs to another session runtime"
        );
        let lookup = |state: &State| -> Result<Arc<ExternalSource>> {
            healthy(state)?;
            ensure!(
                !state.closing && !state.closing_document_panes.contains(pane_id),
                "graphical pane is closing"
            );
            ensure!(
                state
                    .record
                    .registry
                    .graphical_panes
                    .iter()
                    .any(|pane| pane.id == pane_id && pane.source == *identity),
                "graphical source registration is not current"
            );
            state
                .graphical_sources
                .get(pane_id)
                .cloned()
                .context("graphical source is unavailable")
        };
        let source = lookup(&self.inner.state.lock().unwrap())?;
        ensure!(
            SocketStamp::read(&source.path)? == source.stamp,
            "external RFB socket was replaced"
        );
        ensure!(
            Arc::ptr_eq(&source, &lookup(&self.inner.state.lock().unwrap())?),
            "graphical source registration changed"
        );
        Ok(source.path.clone())
    }

    pub(super) fn close_graphical(
        &self,
        id: &str,
        supports_graphical: bool,
    ) -> Result<Option<Value>> {
        let transaction = self.inner.transaction.lock().unwrap();
        let (mut next, info) = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            let Some(info) = state
                .record
                .registry
                .graphical_panes
                .iter()
                .find(|pane| pane.id == id)
            else {
                return Ok(None);
            };
            require_graphical_support(supports_graphical)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            workspace_available(&state, &info.workspace_id)?;
            window_available(&state, &info.window_id)?;
            (state.record.clone(), info.clone())
        };
        let retired_workspace = close_membership(&mut next.registry, id)?;
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        let receipt = commit_projected(
            &self.inner,
            next,
            |state| {
                state.graphical_sources.remove(id);
                if retired_workspace {
                    self.inner.channels.retire_workspace();
                }
            },
            |state| {
                json!({"registry":registry_snapshot(state), "pane_id":id,
            "workspace_id":info.workspace_id, "window_id":info.window_id})
            },
        )?;
        drop(transaction);
        self.notify_session_end();
        Ok(Some(receipt))
    }
}

fn find_leaf<'a>(layout: &'a mut LayoutNode, id: &str) -> Option<&'a mut LayoutNode> {
    match layout {
        LayoutNode::Split { first, second, .. } => {
            find_leaf(first, id).or_else(|| find_leaf(second, id))
        }
        LayoutNode::Leaf { pane_id } | LayoutNode::Graphical { pane_id } if pane_id == id => {
            Some(layout)
        }
        _ => None,
    }
}

pub(super) fn require_graphical_support(supported: bool) -> Result<()> {
    ensure!(
        supported,
        "this operation requires a graphical-pane-capable user client"
    );
    Ok(())
}

pub(super) fn guard_graphical_window(
    registry: &RegistrySnapshot,
    supported: bool,
    workspace: &str,
    window: Option<&str>,
) -> Result<()> {
    if !supported
        && registry.graphical_panes.iter().any(|pane| {
            pane.workspace_id == workspace && window.is_none_or(|id| id == pane.window_id)
        })
    {
        require_graphical_support(false)?;
    }
    Ok(())
}

pub(super) fn terminal_layout(node: LayoutNode) -> Option<LayoutNode> {
    match node {
        LayoutNode::Graphical { .. } => None,
        LayoutNode::Leaf { .. } => Some(node),
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => match (terminal_layout(*first), terminal_layout(*second)) {
            (Some(first), Some(second)) => Some(LayoutNode::Split {
                axis,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (first, second) => first.or(second),
        },
    }
}

pub(super) fn durable_workspaces(registry: &RegistrySnapshot) -> std::borrow::Cow<'_, [Workspace]> {
    if registry.graphical_panes.is_empty() {
        return std::borrow::Cow::Borrowed(&registry.workspaces);
    }
    let mut workspaces = registry.workspaces.clone();
    workspaces.retain_mut(|workspace| {
        let had_windows = !workspace.windows.is_empty();
        workspace.windows.retain_mut(|window| {
            if !registry
                .graphical_panes
                .iter()
                .any(|pane| pane.workspace_id == workspace.id && pane.window_id == window.id)
            {
                return true;
            }
            window.layout = window.layout.take().and_then(terminal_layout);
            registry.panes.iter().any(|pane| {
                pane.workspace_id.as_deref() == Some(&workspace.id)
                    && pane.window_id.as_deref() == Some(&window.id)
            })
        });
        !had_windows || !workspace.windows.is_empty()
    });
    std::borrow::Cow::Owned(workspaces)
}

pub(super) fn project_legacy_result(result: &mut Value) {
    let Some(registry) = result.get_mut("registry").and_then(Value::as_object_mut) else {
        return;
    };
    if registry.remove("graphical_panes").is_none() {
        return;
    }
    if let Some(workspaces) = registry.get_mut("workspaces").and_then(Value::as_array_mut) {
        for workspace in workspaces {
            if let Some(windows) = workspace.get_mut("windows").and_then(Value::as_array_mut) {
                for window in windows {
                    if let Some(layout) = window.get_mut("layout") {
                        prune_wire_layout(layout);
                    }
                }
            }
        }
    }
}

pub(super) fn prune_wire_layout(layout: &mut Value) {
    match layout["kind"].as_str() {
        Some("graphical") => *layout = Value::Null,
        Some("split") => {
            prune_wire_layout(&mut layout["first"]);
            prune_wire_layout(&mut layout["second"]);
            if layout["first"].is_null() {
                *layout = std::mem::take(&mut layout["second"]);
            } else if layout["second"].is_null() {
                *layout = std::mem::take(&mut layout["first"]);
            }
        }
        _ => {}
    }
}
