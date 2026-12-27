# Pane placement and graphical control

`control` takes `{operation,arguments,scope?,reply?}`. Its description lists common signatures and a copyable `window.create` call. Ask `api.help` or `api.schema` for unfamiliar operations only. The default scope is the live execution workspace; wider scopes stay in the same daemon. Use exact IDs and the owning document's revision. Expand compact results only as needed with `detail: true`, `reply: "full"`, cursors or temporary `read_result` pages.

Use the workspace revision to create a window and the window revision to split or change an existing window. All four `spec.size` fields are required for new terminals. Launch managed agents with `argv: ["bkpr","run",HARNESS,...]`; process creation, conversation binding, receiver readiness and OSC status are distinct. Never replay an uncertain mutation or input. Inspect the actual state instead. `terminal_input` requires explicit user authority, never inserts Enter implicitly, and isn't for peer delivery or wake recovery.

## Launch an agent for a branch

1. Choose or create the worktree first. In `window.create` or `pane.create`, set the agent's `spec.cwd` to the absolute worktree path on the owning host.
2. Once the agent is bound, call `discover_agents` with its `pane_id` and `detail: true`. Check `project.repository.root` and `project.repository.branch`. Once a PR exists, check `project.ci.change_request` against the intended repository and PR number.
3. If the pane still points elsewhere, launch in the right checkout rather than relying on `git -C` or a subshell. Missing or stale CI data doesn't confirm tracking. Check the PR directly if needed, especially after CI finishes and automatic refresh stops.

## Show something beside the workspace chat

Use the place the user named if there is one. Otherwise, `whoami.workspace_chat` provides `pane_id`, `window_id`, `window_revision`, `displayed` and `alone` (or is null when Chat is closed). If Chat is displayed and alone, split next to it unless the content clearly needs a full window. In the other cases, open a window in the same workspace. Don't guess Chat from pane titles or positions. `session.inspect` also identifies it as `content: "workspace_chat"`.

For a terminal next to Chat, use `pane.create` with the full layout. Substitute `whoami.workspace_id`, the Chat pane's IDs and window revision, and the authorized command and paths:

```json
{
  "operation": "pane.create",
  "arguments": {
    "workspace_id": "WORKSPACE_ID",
    "window_id": "CHAT_WINDOW_ID",
    "expected_revision": 7,
    "panes": [{
      "reference": "shown",
      "spec": {
        "argv": ["/bin/sh", "-i"],
        "cwd": "/absolute/working/directory",
        "home": "/absolute/home/directory",
        "size": {"cols": 100, "rows": 30, "cell_width": 8, "cell_height": 16}
      }
    }],
    "layout": {
      "kind": "split", "axis": "horizontal", "ratio": 500,
      "first": {"kind": "existing", "pane_id": "CHAT_PANE_ID"},
      "second": {"kind": "new", "reference": "shown"}
    }
  }
}
```

Use `window.create` for a new terminal window or `display.launch` for a graphical app. Reuse an existing pane for the same content. Keep Chat in any layout you publish; don't close, hide or move it, type in it, or take the user's focus. Reply to the original Chat request with what is now visible.

## Graphical pane workflow

This is pixel-based app control, not DOM tooling. Managed Omp, OpenCode 2 and Antigravity can expose these operations for an exact live native binding. Check the live catalog: `control` discovers and captures; `display_input` is also required to send input or release held controls. Tool visibility doesn't prove permission, image support or availability of a display host. Report an unavailable or refused operation; don't work around native tool consent.

1. **Find or launch.** Run `control` with `operation: "session.inspect"` and `arguments: {detail: true}` in the live workspace. Continue with `after: next_cursor` if needed. If the pane exists, keep its returned `display_target`. Otherwise, only if authorized, use `display.launch` with the owner-host app and absolute `cwd`. The example assumes an installed Xterm and `bkpr-xvnc-host` on the Linux owner. Take `session_instance_id` from `whoami` and `workspace_id`, `window_id` and `window_revision` from the selected window item. Split an exact leaf from its `layout`, or omit `split` for an empty layout. To open a new window instead, set `new_window: true`, use the workspace revision, and omit `window_id` and `split`. Keep the receipt's `display_target`. Don't register arbitrary endpoints or pass socket paths or credentials.

   ```json
   {
     "operation": "display.launch",
     "arguments": {
       "spec": {
         "placement": {
           "session_instance_id": "SESSION_INSTANCE_ID",
           "workspace_id": "WORKSPACE_ID",
           "window_id": "WINDOW_ID",
           "expected_revision": 7,
           "split": {"pane_id": "EXISTING_LEAF_ID", "axis": "horizontal", "ratio": 500}
         },
         "title": "GUI check",
         "argv": ["xterm", "-title", "GUI check"],
         "cwd": "/absolute/working/directory",
         "width": 640,
         "height": 480
       }
     }
   }
   ```

2. **Capture before acting.** Use `control` with `operation: "display.screenshot"` and `arguments: {target: DISPLAY_TARGET}`. Use the complete returned target. Capture is read-only and needs no TUI. Read the PNG block and the separate JSON text with `target`, `width`, `height` and `geometry`. If no image reaches you or `geometry` is null, don't send input.

3. **Check control, then send one deliberate action.** For authorized input, call `whoami` and `display.inspect` (through `control`, with the same target). Require `control.holder.kind == "agent"` and exact matches from `control.holder.agent`: `launch_id` and `binding_generation` must match `whoami.launch_id` and `whoami.binding_revision`. `control.geometry` must still equal the screenshot geometry. The creator's live binding starts with control of its own managed pane; on any other managed display, only the user can grant it. External displays are observation-only.

   For an authorized click at source pixel `(320,240)`, call `display_input` with `operation: "display.input"` and `arguments: {target: DISPLAY_TARGET, control_revision: CONTROL_REVISION, geometry: SCREENSHOT_GEOMETRY, input: {event: "pointer", x: 320, y: 240, buttons: 1}}`. Use the inspected `control.revision`, not the binding revision, and the complete screenshot geometry. Wait for `{"result":"applied"}` before sending the same event with `buttons: 0`, and check that edge's receipt too. Keys use X11 `keysym` and explicit `down`. Use `control` → `api.schema` if needed; don't send GUI events through `terminal_input`.

   If a gesture is interrupted and may still hold a key or button, stop it and inspect the same target. If you are still authorized to clean it up and the exact holder and original `control.revision` are unchanged, send a separate release-all via `display_input`: `operation: "display.release"`, `arguments: {target: DISPLAY_TARGET, control_revision: ORIGINAL_CONTROL_REVISION}`. It needs no geometry and isn't a replay of an edge. If its `{"result":"applied"}` receipt is missing, report cleanup as unconfirmed. Don't retry an ambiguous release or send cleanup under a new controller revision.

4. **Recapture to verify.** An applied receipt doesn't prove the app changed. Compare a fresh screenshot with the intended result. After resize, recapture and choose coordinates again, rather than stamping old pixels with a new revision. Stop on a stale or revoked grant. After an unknown launch or input outcome, inspect or recapture before deciding what to do next; never replay it.
