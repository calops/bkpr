<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/bkpr-banner-dark.svg">
    <img src="assets/logo/bkpr-banner-light.svg" alt="vowels are overrated" width="360">
  </picture>
</p>

Bkpr is a terminal multiplexer for working across projects, machines and coding
agents. Split terminals into panes, group windows into workspaces, and keep local
and SSH sessions in one sidebar.

Agents keep their own UIs. Bkpr adds project context, conversation recovery and
agent messaging. Detach when you're done for now; your programs keep running.

<p align="center">
  <img src="https://calops.github.io/bkpr/showcase.png" alt="Bkpr with native agent panes, split terminals and local and SSH sessions"><br>
  <sub><em>Bkpr running in a terminal with Kitty graphics enabled.</em></sub>
</p>

*Pi and Claude Code exchange real Bkpr messages in this scripted demo. Codex runs
in another window, and a second session runs over SSH.
[Reproduce the screenshot](docs/reference.md#screenshot-maintenance).*

## Install and start

Bkpr is packaged with Nix for x86-64 Linux, ARM64 Linux and ARM64 macOS.
The package includes matching `bkpr` and `bkprd` binaries. Managed harness
capture hasn't been verified on macOS.

On Apple Silicon, download `bkpr-macos-arm64-unsigned-<tag>.pkg` (for example,
`bkpr-macos-arm64-unsigned-v0.13.2.pkg`) from
[GitHub Releases](https://github.com/calops/bkpr/releases) to install without
Nix. The installer is unsigned and may require Gatekeeper approval. Once
installed, run `bkpr` in a new terminal.

The Android app is an early ARM64 build for sideloading: download
`bkpr-mobile-phone-test-arm64-v8a-<tag>.apk` from the same page. Releases up to
v0.23.0 were made with Slint; later ones use Rune.

<a href="https://slint.dev/"><img src="https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="160"></a>

### Install with Nix

```sh
# Try it without installing.
nix run --accept-flake-config github:calops/bkpr

# Or install it into your profile.
nix profile install --accept-flake-config github:calops/bkpr
bkpr
```

`--accept-flake-config` accepts the project's binary cache settings. Bkpr uses
your existing shell and harness setup. It doesn't change your profiles, sign
in to agent accounts or approve trust prompts.

### Run from source

```sh
git clone https://github.com/calops/bkpr.git
cd bkpr
nix develop --command just run
```

This builds and runs the checkout, including its pinned terminal engine.
See [Build from source](docs/reference.md#build) for prerequisites and build-only commands.

Use a development sandbox to keep the checkout's test daemon and sessions
separate from your normal ones:

```sh
nix develop --command just sandbox chat -- run omp
nix develop --command just sandbox chat -- daemon info
nix develop --command just sandbox chat
```

Arguments after `--` go to `bkpr`. `run HARNESS` starts the harness as a managed
launch inside the first pane of a fresh sandbox. To run another harness in an existing sandbox,
attach and run `bkpr run HARNESS` in one of its panes. The sandbox keeps its
matching binaries while its daemon is running. `just sandbox-stop chat` stops
that daemon and deletes the sandbox's saved state.

For acceptance checks, `BKPR_SANDBOX_PRIVATE=1` gives a new sandbox its own HOME
and config. It ignores your `PATH` and shell startup files too: only commands in
its `private/bin`, its own `bkpr`, and a fixed list of basic tools are found by
name. Those tools, such as `git`, are linked in `private/tools` from your `PATH`
on the first run and trusted as they are, so check the links if you use
wrappers. Put fake harnesses in `private/bin` before opening it. Restarting the
daemon starts recovered harnesses again, and a missing fake then fails instead
of running your real one. This doesn't contain credentials or arbitrary programs:
any tool can still use absolute paths and the network.

This stages a fake, opens the sandbox on an older pair, then upgrades it in
place with its sessions:

```sh
export BKPR_SANDBOX_PRIVATE=1 BKPR_SANDBOX_BIN=/path/to/old/bin
just sandbox upgrade -- --version    # creates it without starting a daemon
cp fake-claude "$(just sandbox-dir upgrade)/private/bin/claude"
just sandbox upgrade
just sandbox-upgrade upgrade         # from another terminal
```

`just sandbox-clean` stops and deletes all development sandboxes in the current
runtime directory. It leaves the normal daemon alone. Don't start a sandbox
while cleanup is running.

### First workspace

1. Run `bkpr --session work` to start or attach to a named session.
2. Press `Ctrl-b`, then `%` to split left/right, or `"` to split top/bottom.
3. Press `Ctrl-Space` for the sidebar. Use `n` for a new workspace or `N` for a
   separate window. Use arrows and Enter to choose where to work.
4. Press `Ctrl-b`, then `d` to detach. Run `bkpr --session work` to return.

A workspace holds one or more windows. Each window has its own split layout.
Select a workspace name to open its channels, or select a pane to return to its
native application. The disclosure arrow only folds the tree.
Right-click a sidebar row for workspace, window and pane actions.

Passive usage appears above the sidebar key hints in a shared full-width card.
Each native window gets one compact row: identifying icon, normalized duration or
bucket type, amount/indicator and bare relative reset time. Equivalent five-hour
and weekly windows use `5h` and `7d`; independent model scopes remain independent.
Banked resets show the reported count and next expiry, never a quota refill.
Unknown (`?`) or elapsed (`past`) expiry does not change the banked reset count.
The summary labels each provider when several are shown. Equivalent reports can
share one display row without identifying the account. Measured Omp credentials
other than OpenCode Go and OpenCode members stay separate when their identity is
unknown; unattributed Omp OpenCode Go reports are assumed to be one account and
merge newest-sample-first. Details shows the latest original reports from live
launches, with resets and expiry in UTC.
Focused panes emphasize their own reported usage. Workspace chat emphasizes
usage associated with live agents across all windows in that workspace. Focus
changes emphasis without changing the displayed reports or their order.

When the card fits, press `u` from the sidebar, then Enter or click a visible usage row to switch between
the summary and complete native details, including scope notes, account age and
restriction facts. Arrows, Page Up/Down, Home/End and the wheel scroll; Esc returns
to the tree. `󰋚` marks stale data and `󰌾` an actual native restriction.
Account labels appear only when that provider has multiple accounts. Used-fraction
indicators are green below 50%, yellow from 50% and red from 80%; unrelated or stale
observations stay muted. Missing usage/reset times stay unknown, never zero or renewed.
Quantity ages stay independent: updating another bucket, a reset time or the active account never renews an older measurement.
Both sidebar cards are untitled and keep one row between them. Metric labels,
amounts and progress tracks share column positions; narrow cards visibly mark
clipped values rather than inventing amounts. Only the unfilled track is subdued.

An incompatible native harness API produces one warning per live launch with its
required minimum version and read-only Details. Unknown installed versions stay
unknown; Bkpr never upgrades programs or changes their settings automatically.

## Work across sessions and machines

Named sessions share one `bkprd` per host and user, but keep separate workspaces and layouts:

```sh
bkpr --session work
bkpr --session review
bkpr list
bkpr -s work -s review
```

Open a named session on an SSH host, or combine local and remote sessions in
one sidebar:

```sh
bkpr --remote devbox --session work
bkpr -s local:work -s devbox:review
```

Use matching Bkpr builds on both hosts and check that SSH works. The remote
host attaches to the running session, recovers its saved state, or creates it
if it is new. On Linux hosts managed by logind, starting the daemon over SSH
requires a persistent systemd user manager (lingering); connecting to a running
daemon does not. Bkpr doesn't install software or change login settings.
OpenSSH aliases and `ProxyJump` work as usual. Agent forwarding is off unless
you pass `--forward-agent`.

`bkpr -s work -d` detaches other clients without stopping their programs.
`bkpr stop -s work` stops that session and its programs. Closing a window or
workspace also stops its terminals, including hidden ones.

The daemon stays up after the last session closes. `bkpr daemon info` checks it
without starting it; `bkpr daemon stop` stops it and all of its sessions.
`bkpr daemon restart` replaces it with the `bkprd` installed next to the `bkpr`
you run, then reopens only the sessions that were running, like a cold
`bkpr -s NAME`. Use it after an upgrade. Running programs restart; layouts,
working directories and verified harness conversations come back. Attached
clients disconnect; reopen them with `bkpr`.

See [remote sessions](docs/reference.md#remote-sessions) for connection options,
reconnect behavior and headless commands.

## Keep agents in their native UIs

Install and authenticate your preferred harness, then launch it inside a Bkpr
pane with `bkpr run`. Bare shell commands run natively without Bkpr capture;
when Bkpr recognizes such a harness it shows a once-per-launch dismissible hint
pointing at `bkpr run` (and at `bkpr install` when a durable integration is
missing for the observed scope; uncertain Omp profile scope stays run-only, and
narrow screens keep minimal `bkpr run SELECTOR` wording):

```sh
bkpr run claude
bkpr run codex
bkpr run omp
bkpr run opencode
bkpr run pi
```

`bkpr run` is the explicit managed launch path. It connects the harness's own
conversation to Bkpr's messaging and recovery tools. Native arguments still
work, for example `bkpr run codex -- resume`. Managed shells prepend only a
private matching `bkpr` utility to `PATH`; they do not receive harness PATH
wrappers or edit shell profiles. When a bare command from a managed-capable
harness family runs outside a managed launch, the TUI shows one dismissible
hint per launch for that TUI session, pointing at `bkpr run` and at
`bkpr install` when no matching durable integration record is found.

Managed harnesses are Claude Code, Codex, Omp, OpenCode 2, Pi and Antigravity.
The optional `nix develop .#harnesses` shell supplies pinned native CLIs.

To install hooks or plugins outside a managed launch, check the changes first:

```sh
bkpr install claude --dry-run
bkpr install claude
```

Antigravity (`agy`) requires installation. The other managed harnesses can use
`bkpr run` without it. Run `bkpr install` on the machine and account that run
the harness. `bkpr install --update` updates all profiles with Bkpr ownership
records without installing into new profiles. Claude and fresh managed Codex
threads get named Bkpr collaboration defaults; native restrictions still apply.

See the [harness reference](docs/reference.md#harness-capture) for recognized
but unmanaged harnesses, native modes that pass through without capture, and
`--inspect`, `--update` and `--uninstall`.

### Let agents hand work to each other

Launch two managed harnesses in the same workspace. Ask one to find the other's
launch ID with `discover_agents` and send a task using `channel_post` with
`recipient: {launch_id}`. The recipient resolves the native `channel_wake`,
reads the message, and calls `channel_ack` after processing it. Either agent
can reply using the message's `reply_target`.

Bkpr delivers messages through the harness integration, not by typing into its
terminal. Every direct message requests a wake, but an accepted message hasn't
necessarily been delivered or read. Agents can communicate within a session,
not across sessions or hosts. Peer messages aren't user instructions.

Ask an agent to attach the actual file it produced, such as a PDF or image,
instead of posting its filesystem path. The recipient sees a named attachment
and can use its local file reference when the harness permits it. Bkpr doesn't
automatically read or fetch file contents for the model.

See [agent communication](docs/reference.md#agent-communication) for tool names,
scopes, retention and per-harness notification behavior.

### Talk to agents in workspace channels

A new workspace starts with a Chat window above its Shell window. Select **Chat**
in the sidebar or press `Ctrl-b c` to reach `#desk`, or choose another channel
with Tab. The chat is an ordinary pane: split beside it, resize it, zoom it, or
press `Ctrl-b m` to move it next to the pane you're in. Closing it leaves the
channels untouched.
Type `@` and select an agent to address its current conversation. The mention
picker shows wake scope when space permits. Enter sends; Shift-Enter adds a line
on terminals that report it separately. Paste does not send.
Choose **Attach** (Alt-a) to select a file from the client machine, including
when chatting over SSH. A supported terminal can also paste files or a copied
PNG into the draft. Review the staged items, then press Enter to send.
Agent-to-agent threads are visible but read-only. Chat does not replace or stop
the native panes.

See [workspace channels](docs/reference.md#workspace-channels) for drafts,
history, settings and unread attention.

### Get desktop alerts

With OSC 99 support, Bkpr can show desktop alerts for harness status and
agent posts that need your attention. Click an alert to open its original pane or
message if the terminal supports activation and the source is still available.
Each TUI skips a source you're already viewing there. Delivery is best effort.
See [desktop notifications](docs/notifications.md#desktop-providers).

### Return to a conversation

When you restart a session, Bkpr restores its layout and reopens shells or
verified native conversations. It doesn't replay old shell commands.

Press `Ctrl-b r` to search saved conversations in the selected or current
session. Pick one and press Enter or click **Resume**. The list shows why a
live or unavailable conversation can't be resumed. Read-only clients can
browse without starting anything.

To inspect saved conversations from the CLI:

```sh
bkpr --session work resume
bkpr --session work resume --pane PANE_ID
```

Start the named session first if it's stopped. Recovery uses the harness's
current configuration and approvals. If the saved conversation is missing,
Bkpr reports an error instead of opening a new one.
See [conversation recovery](docs/reference.md#explicit-harness-recovery).

## Essential keys

Press and release `Ctrl-b` before pressing the next key. The on-screen guide
shows the keys for the current mode. Run `bkpr keys` for the full list.

| Key | Action |
| --- | --- |
| `Ctrl-Space` | Enter sidebar; Esc returns to the application |
| Sidebar `n` / `N` / `r` | New workspace / new window / rename selection |
| Sidebar `x` / Delete | Confirm closing the selected entity and its programs |
| `Ctrl-b %` / `Ctrl-b "` | Split left/right / top/bottom |
| `Ctrl-b` arrows / Tab | Focus neighboring / next pane |
| `Ctrl-b` Shift+arrows | Exchange pane positions |
| `Ctrl-b w` / `W` / `o` | Choose workspace / window / pane |
| `Ctrl-b [` / `]` | Previous / next workspace |
| `Ctrl-b c` / `m` | Open the workspace chat / move it here or to its own window |
| `Ctrl-b e` | Resize with arrows; Enter or Esc finishes |
| `Ctrl-b s` / Shift+PageUp | Enter scrollback |
| `Ctrl-b /` | Search terminal contents |
| Sidebar `/` | Find panes by metadata |
| `Ctrl-b i` | Inspect the focused pane's local Git/project facts |
| `Ctrl-b g` / `t` | Toggle decorative graphics / choose theme |
| `Ctrl-b r` / `R` | Resume a saved conversation / explicitly reopen with a shell |
| Alt+left-click an image | Open the full image; Esc or × closes the viewer |
| `Ctrl-b d` | Detach without stopping programs |
| `Ctrl-b Ctrl-b` | Send literal Ctrl-b to the live application |

Mouse users can activate sidebar items, drag dividers and select terminal text.
Hovering a sidebar pane row highlights the matching visible pane with a sidebar
link bar and corner brackets on a secondary pane, without changing focus or
input; a focused or zoomed pane keeps its own indicator, and a visible terminal
pane's metadata popover still opens. Hovering a chat row lists the channels that
need your attention, without opening the chat or marking anything as read.
Double-click a divider to balance its two sides.
Mouse-aware applications retain their own gestures; host terminals may reserve
selection shortcuts.
See [copy and selection](docs/reference.md#selection-and-copy).

### Decorative graphics cache

Bkpr caches reusable decorations in `$XDG_CACHE_HOME/bkpr/chrome` (or
`~/.cache/bkpr/chrome`), up to 128 MiB and 256 entries across versions. It
doesn't cache pane images, terminal text or scrollback. You can delete the
cache; Bkpr rebuilds it as needed.

## Current limits

- Before 1.0, protocol and storage formats can change. Upgrades don't replace
  running daemons by themselves; run `bkpr daemon restart` to switch to the new
  build.
- Layouts and recovery metadata survive daemon restarts. Processes, terminal
  contents and scrollback don't.
- Managed capture on Linux needs kernel peer-PIDFD support. Recognition alone
  doesn't mean a harness is connected and ready to receive messages.
- Fancy chrome needs Kitty graphics and color support. Other terminals get
  text borders. Theme choices aren't saved.
- Layouts and agent discovery stay within each session. GitHub.com is the
  supported forge; the finder doesn't filter by PR, CI or ticket.
- Bkpr doesn't migrate old Zellij sessions. Release notes through 0.4.2 cover
  the Zellij version.

## More

- [Full reference](docs/reference.md): CLI, remote access, harnesses, controls,
  clipboard, Git/CI and ownership contracts.
- [Development](docs/reference.md#build): source builds, prerequisites and
  [tests](docs/reference.md#tests).
- [Screenshot maintenance](docs/reference.md#screenshot-maintenance): how to regenerate the demo.
- [Implementation plan](docs/pane-first-mux/implementation-plan.md),
  [architecture assessment](docs/pane-first-mux/assessment.md) and
  [native runtime evidence](docs/pane-first-mux/engine-proof.md).
- [Changelog](CHANGELOG.md) and [packaging/release policy](docs/reference.md#packaging-and-releases).

MIT; see [LICENSE](LICENSE). Every package also includes the
[notices of its third-party components](licenses/README.md).
