//! A read-only client can't reopen a chat that nobody displays. Give it a window
//! of its own for that chat. Only this client's snapshot changes.
use bkpr_protocol::{ChatPaneInfo, LayoutNode, RegistrySnapshot, Window};

/// Add a local chat window to every workspace whose chat isn't displayed.
pub(crate) fn project(registry: &mut RegistrySnapshot) {
    let RegistrySnapshot {
        workspaces,
        chat_panes,
        ..
    } = registry;
    for workspace in workspaces {
        let displayed = chat_panes.iter().any(|pane| {
            workspace.windows.iter().any(|window| {
                window.id == pane.window_id
                    && crate::controller::contains_leaf(window.layout.as_ref(), &pane.id)
            })
        });
        if displayed {
            continue;
        }
        chat_panes.retain(|pane| pane.workspace_id != workspace.id);
        let pane = ChatPaneInfo {
            id: format!("local-chat:{}", workspace.id),
            workspace_id: workspace.id.clone(),
            window_id: format!("local-chat-window:{}", workspace.id),
        };
        workspace.windows.insert(
            0,
            Window {
                id: pane.window_id.clone(),
                name: "Chat".into(),
                revision: 0,
                layout: Some(LayoutNode::Chat {
                    pane_id: pane.id.clone(),
                }),
            },
        );
        chat_panes.push(pane);
    }
}
