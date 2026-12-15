# bkpr executable

Own user CLI/bootstrap, utility dispatch and native harness adapters; the default terminal application lives in `bkpr-client`. Depend on protocol/client/framework, not backend implementation. `cli.rs` defines public commands; `harness/mod.rs` dispatches native utility arguments before TUI initialization.

The launcher waits for one bounded readiness record on daemon stdout, then checks the private host socket and identity. Closing the readiness pipe cancels the wait, not the daemon. Do not infer readiness from the socket file alone.
- The headless local `request` command opts in to graphical registry metadata. `graphical_attach` selects the exact owner runtime/window and uses an owner-host private Unix socket locator; it never creates viewer authority or starts a display.
- `launch` routes once to the session socket inherited by a pane; the daemon proves foreground job ancestry. The CLI passes literal argv and its current directory, unlike the owner-shell graphical form.

Only an initial interactive SSH attachment may invoke `__remote-helper --stdio --open-session COLS ROWS CELL_WIDTH CELL_HEIGHT`. Validate the compatible hello and any requested forwarded agent socket before resolving or starting the host. Open or recover through `session::ensure_server` with the helper host's own roots, working directory, HOME, shell and matching sibling `bkprd`. The plain `--stdio` invocation is existing-only, including headless access and reconnect. Keep daemon stdin null, readiness stdout private and stderr logged; never inherit the connection's SSH context into a long-lived daemon. Agent forwarding remains attachment-scoped and is not bootstrap state.

The existing-only `__remote-notifications --stdio` helper resolves the ambient canonical host socket without selecting a session or starting the daemon. Admit only typed push-management operations and one session-scoped, bounded notification inspection; keep subscriptions and nonces on stdin.

On logind-managed SSH startup, `session/systemd.rs` verifies lingering and the runtime root before asking the user manager to launch the daemon. Match the private socket's ready PID to that exact transient service; a detached POSIX session alone does not survive login cgroup cleanup. An existing host never needs a second service.

`session/administration.rs` owns explicit stop routing independently of the native data-plane family. Inspect and fence the exact host/session incarnation over frozen BKPA v1; never escalate a session stop to a host signal. Pin the mutation connection before observation for known legacy native owners, validate private paths and named manifests, and never replay an uncertain shutdown.

## Harness authority

Managed launches obtain authority through the backend's verified launcher/PTY ancestry checks. Keep capture credentials launch-local; persisted native settings contain code references only. Native bindings, first-prompt facts, notification readiness and OSC semantic status remain distinct. Preserve native interfaces, arguments, consent and unmanaged opt-outs. Codex's private app-server/proxy and OpenCode 2's standalone service are ownership boundaries, not optional installer shortcuts.

`harness/assets.rs` owns private credential files; `integration/shared/native.ts` owns native callback subprocesses. Shared MCP belongs to `harness/agent.rs`; extensions bind native sessions and receivers rather than duplicating tools. Ordinary execution never edits native profiles. Explicit durable operations belong to `harness/install.rs` and its native definitions; preserve unrelated configuration and refuse conflicts. Inspect/dry-run must not create files or invoke onboarding.

`harness/agent_display.rs` decodes one complete fresh RFB baseline off the MCP reader thread and uses the existing `png` and `base64` crates for a bounded image result. Preserve server-painted cursors. Match only the opening geometry against the handshake; an observed DesktopSize always clears it. A final authorized inspection can invalidate, never restamp, captured pixels and must not require healthy input. Capture slots cover image response write or drop. Images aren't generic paged results. Display launch, observation and input require a harness-authenticated exact binding; native consent defaults do not grant them.

Screenshot dimensions and fences are JSON text beside the MCP image block, not `structuredContent`: [OpenCode may discard image blocks in favor of structured content](https://github.com/anomalyco/opencode/issues/32832).

`harness/collaboration.rs` owns the exact default native tool names for Claude and Codex. Defaults cannot replace native ask/deny/filter policy or approve control, terminal input or file transfers. Claude defaults stay launch-local alongside the exact verified MCP registration; preserve external MCP sources and never write account-wide name-only grants. Explicit update/uninstall may remove only identifiable legacy owned rules, respecting the schema-1 journal's preserved entries.

On the managed Codex TUI connection, `codex_startup.rs` excludes ephemeral user forks before they can replace a pending or active selection. Codex 0.177.4 sends these for temporary `/side` chats. Ordinary interactive forks omit the flag. Other app-server clients can request ordinary ephemeral forks, so keep this distinction local to the TUI and recheck both paths on upgrades. Resumes and other user forks are tentative: nothing changes at the request, and the response's `thread` decides. Once the launch is bound, a thread Codex marks `ephemeral`, with a `parentThreadId` or `attachedToThreadId`, a non-`user` `threadSource` or a `subAgent` source is ignored; unmarked threads switch, so a vanished field falls back to switching rather than refusing `/resume`. Tickets keep last-requested-wins among overlapping deliberate selections. Reopening the bound thread updates usage but never rebinds. On Codex upgrades, recheck a subagent view and an ordinary `/fork` and `/resume` against these fields.

Codex thread defaults query the existing private app server through a loopback WebSocket only after admitting an exact fresh user selection. Recheck its connection and sequence after unlocked config I/O. Use Tungstenite's handshake-only build (no TLS); the 0.30 release reuses the workspace's existing `rand` 0.10 and `http` 1 dependencies.

Channel file tools open explicit source and destination paths in the calling MCP helper, never in the Codex supervisor or the daemon. The authenticated Codex relay hands the caller a single admitted upload stream, not the launch credential or a general request connection. Use the already locked `rustix` (`net`, MIT/Apache-2.0) for owned `SCM_RIGHTS` descriptors instead of raw ancillary parsing. MCP replies carry only metadata; local access denial never triggers a daemon download. Explicit save publishes a fresh file without clobbering.

The Codex caller keeps its relay control socket through the final upload receipt. The supervisor revokes the data socket on caller exit, control disconnect or relay shutdown. AGY admits one binding-changing call at a time; while a file call holds that slot its reader still processes ping and matching cancellation. File workers decide whether FIN completed; MCP must not turn a drained receipt into an unknown outcome.

Role MCP tools use the same managed launch authentication as channel tools. Native adapters accept exactly one channel or role wake pointer per notification. Preserve shared notification generations, launch-local binding validation and the harness's own consent and acknowledgement rules.

Usage capture is launch-scoped and independent of conversation binding or semantic status. `codex_usage.rs` observes existing private native traffic on a bounded off-forwarding worker; `integration/shared/usage.ts` shares native header projection and callback publication across Omp/Pi. Keep sequences monotonic across native reconnects/module reloads, retain the provider's actual observation time on selection-only updates, and never replay uncertain acceptance. Managed and explicitly installed bundles use the same asset lists. Native read-only quota APIs are approved; model requests, credential scraping, PTY parsing and fabricated windows are not.

Codex quota identity is an exact native backend ID, same-auth-generation correlated workspace routing, or an opaque launch/generation-local observation key for a proven subscription. Never relabel an older anonymous notification from later account metadata. Unknown account-update reasons retire pending reads; `workspaceRoutingReady` is same-owner metadata. Untagged quota notifications remain ineligible after auth retirement on that connection, including after a fresh correlated read; preserve its honest measurement until the native TUI issues another attributable read.

Quantity timestamps belong to each window: sparse/reset-only/sibling updates do not renew retained quantities. Omp uses each native report's `fetchedAt`; cached banked reset listings have no independent native measurement time and report explicit zero (unknown). Account receipt/selection time is only a legacy fallback.

Codex's pinned `d87c8990222a2310c8bd40ab4b0af1976b561331` native `app-server-transport/src/outgoing_message.rs` and `app-server-protocol/src/rpc.rs` serialize success IDs before results, notifications with method before params, and errors before IDs. Route with bounded Serde scalar projections, not a whole-body metadata scan; bounded small-message fallback handles other key order. Capped quota bodies decode on the worker. Rare positively identified large settings retain the existing native frame bound and use one synchronous borrowed projection to compact thread/provider IDs; never retain their instructions/config or change forwarded bytes.

Claude's data-only usage mod is packaged by `claude::USAGE_FILES` plus the generated helper entry. Both installation modes use native `--plugin-dir` and the validated private capture file; installed bundles retain their shared lease. Never register a global marketplace or footer wrapper for this collector. Native mod checkpoints stay volatile and generation-fenced across clear/reload.

`harness/agy_usage.rs` owns bounded, cancellable standalone quota utilities, joined on interactive exit. Require a parsed native version of at least 1.5.28 before `usage --json`; never use prompt mode or footer hooks. Retain the last good observation on refresh failure, without inventing account identity or selection.

Every quota utility/helper gets a fresh process group. Its std `Child` remains unreaped through `waitid(WNOWAIT)` and group termination; normal return, cancellation and future drop signal that owned group before exact root wait. Cleanup runs on the dedicated collector worker, not a global reaper. Tokio owns nonblocking pipe conversion and SIGCHLD notification. Evaluated `process-wrap` 11.1.0 (MIT/Apache-2.0): its Tokio group `wait` reaps the root before wildcard group waits, which cannot preserve this ownership order; retain narrow lifetime glue instead. These group guarantees do not claim cleanup of a descendant that deliberately leaves the group.

Omp reset inventory uses `UsageUnit::Resets` with its exact native count in `remaining`. `next_expiry_at_ms` requires complete, dated banked-credit coverage; never substitute redemption cooldown or quota refill. Keep per-credit facts in details, including paused credits, and do not age an observed balance into a different count.

## Installation boundaries

`install/` describes native files and owned slots; maintained JSONC CST and `toml_edit` preserve unrelated syntax, while Saphyr only reads native Omp YAML policy. Use `url` for native file-URI resolution, not ad hoc escaping. Profile-scoped records bind executable/version and immutable asset hashes. Persistent commands carry `--installation` explicitly because native MCP clients may filter profile/XDG environment variables.

Bulk updates enumerate and validate records and pending journals under the same per-harness lease as explicit writes. Rebuild native definitions at recorded paths, reject native file-selection drift, and never adopt unrecorded registrations.

Omp's compiled legacy shim traverses relative imports, not `file:` re-exports; its discovery loader uses `pathdiff` so native package imports are rewritten. Keep the main-context binding guard. Parse TOML documents with `toml::from_str`; `Value::from_str` parses an individual value.

The managed Omp extension owns its MCP child. Keep the tool catalog and execution in the Rust MCP server, and leave unrelated servers under Omp's configured host. Never accept another Omp process's daemon as proof of the caller's launch.

Omp forwards a successful MCP PNG block as native image content alongside its text metadata. Keep image bytes out of the text block and structured metadata; error results remain text-only.

Use Omp's native discovery at activation to detect competing MCP registrations; the installer owns its recorded profile files, not project or third-party configuration.

Omp subscriber recovery stays within the selected native binding. Bound automatic retries across short-lived helpers; rearm an exhausted budget only on a new conversation or a root user prompt. Retire queued callbacks and timers on binding changes or shutdown. Reconnection is not permission to reoffer a claimed aside.

Managed execution supplies `BKPR_INTEGRATION_FILE` only after scrub; it names a 0600 grant file in a 0700 launch root, never persistent configuration. Installed commands do not begin capture or discover a daemon. Missing context is inactive; malformed present context fails closed. Keep Codex relay transport and Antigravity native root metadata/context intact.

Installation leases serialize Bkpr writers, not native applications. Sync files and newly created parent directories; compare before writes and conditionally roll back both settings and ownership metadata. Journals contain only declared owned values/hashes, never full user configuration. Keep explicit `LOCK_UN` on lease drop. Bundle cleanup retains referenced/live-leased versions and a bounded previous-version cache; changed or foreign contents are retained with diagnostics.

## Verification

Use the checkout's incremental Cargo target, eight jobs and root instructions. Preserve public executables serving live sessions; freeze matching private debug binaries for native fixtures. Native installation tests use private HOME/XDG, verified raw native executables and fake loopback providers, with no approval seeding or real credentials. Run permission-sensitive tests as the actual host user. A successful configuration write is not proof a native extension loaded or a conversation bound; verify the actual native path and report restart/trust requirements honestly.
