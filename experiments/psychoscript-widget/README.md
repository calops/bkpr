# PsychoScript chat widgets

The viewing TUI offers **Run** by default on Linux when the terminal, kernel and
`bkpr-widget-host` support it. Set `BKPR_WIDGETS=0` to turn it off or `BKPR_WIDGETS=1`
to enable it explicitly. Other values turn it off, and no setting enables Run on
macOS or other unsupported platforms. `bkpr-widget-gpu` is optional and handles
effects the CPU painter can't draw.

## Format

Attach a file named `*.psychoscript` (media type `text/x-psychoscript`, at most 64 KiB)
and reference it like a picture, in the same post:

```md
![CI on main](attachment:ATTACHMENT_ID)
```

The reference takes one line with a **Run** button and its description. Nothing is
fetched or run before Run is pressed, and no other room is reserved. The file card stays below the post, so the source can still be
saved and opened. Other clients show the description and the file card. There is no code
fence. The viewer reports its capability to the daemon.

## How it works

The TUI (`crates/bkpr-client/src/inline_widget.rs`) reads the posted file through the
normal channel access check. `crates/bkpr-widget-client` then starts `bkpr-widget-host` and
sends it the script. The host lays the widget out and paints RGBA pixels on the CPU, which
the TUI shows as ordinary Kitty image tiles.

A widget moves to the GPU when the CPU painter can't draw it (free rotation, blur) or took
over 8.3 ms for 8 frames in a row. `bkpr-widget-client` then starts `bkpr-widget-gpu` for
that widget. The host sends a list of shapes and the glyph images it uses instead of pixels,
`bkpr-widget-client` passes them on, and the GPU process returns the changed pixels. The move
is for good: what a frame costs hardly varies within one widget, and switching repaints
everything. If the GPU process fails, it is started once more, then the CPU takes over or
the widget stops with a message.

Building the drawing programs takes most of the GPU's start. When that was slow,
`bkpr-widget-client` runs it a second time, without any widget data, to store the result in
`$XDG_CACHE_HOME/bkpr/widget-gpu`. Later starts only read it. On the test machine, a start
fell from 580 to 140 ms on an NVIDIA card and from 390 to 16 ms on an Intel one. A new
driver version builds and stores again. The directory can be deleted at any time.

Compressing a frame happens in its own thread while the next one is drawn. One finished
frame can wait; there is no queue and no frame is skipped, as each holds only changes.
After sending at least 1 MiB of changed tiles in a widget frame, the TUI waits for
the terminal's reply or a timeout before sending another large frame. Small updates
from other widgets and error messages don't wait.

- The script's content picks the widget's height, up to 24 rows and 72 columns. Taller
  content is drawn smaller, whole and at the same aspect.
- **Maximize**, or Alt+click on the widget, fills the screen until Esc or ×. The script
  keeps running with the same layout and state, only drawn larger.
- The TUI asks for every frame, at most 120 a second, whether the widget animates or the
  pointer moves. A widget that is scrolled away or at rest gets no requests, so both
  processes sleep. Time out of sight ends at the script's next timer, so missed ticks
  aren't made up for. In sight, a late frame runs every tick that was due, and the clock
  stays right. A script that needs more than 8 ms for that skips the rest of its ticks.
- `performance.now()` reads that clock in milliseconds. Countdowns and stopwatches should
  use it: `Date.now()` runs on out of sight, and counting ticks runs slow in a busy
  widget. Rune restarts an interval when it ran, not when it was due, so a widget with
  40 ms renders and a 16 ms timer counted 26 ticks of a second in 30 seconds. Each time
  out of sight can move the clock on by up to the wait for the next timer.
- Replies hold only changed rectangles. Only the 128-pixel tiles they touch are sent to
  the terminal.
- Clicks and hover go to the widget, the wheel scrolls the chat and typing stays in the
  composer. A press released elsewhere is cancelled.
- Up to 8 widgets run at once per client, each in its own processes, so one failing or
  being stopped leaves the others alone. At most 2 draw at the same moment, in turn, and
  the visible ones share 400 MiB of new pixels a second, or 1200 MiB for those on the GPU.
- Stop, opening another channel or session, hiding the chat or closing the TUI ends its
  processes and forgets the widget's state.
- Scrolling away, or a history too short for it, only pauses it. Stop stays available.
- Without Kitty graphics, or after a failure, text replaces the widget.

The host is a separate program because Rune's script engine needs rustc 1.99.1 while Bkpr
pins 1.96.1, and because a script can hang in ways only killing its process can stop. The
GPU has its own process because a graphics driver needs far more of the system than a
script may have.

## Drawing

Four nodes add to PsychoScript's own. Rune draws all of them, on the CPU or the GPU.

[The guide for agents](../../integration/widgets/guide.md) lists them. It is all an agent
has to read, about 1,000 tokens, and only when it writes a widget: Bkpr serves it as
`bkpr://widgets/guide`. The instructions every agent gets can point to it in a dozen
words. That pointer and the guide itself appear only when the daemon knows of an attached
client that can run widgets (`widgets` in `whoami`).

Each terminal client reports that about itself when widgets are enabled, its terminal has
confirmed Kitty graphics, its kernel supports the sandbox and it finds a `bkpr-widget-host`
it can run and trusts. Run appears under the same conditions. A client that shows several
sessions tells each of them, also those in the background. The daemon forgets it when that
client leaves. A client over SSH reports it the same
way, because widgets run where the client is, not where the agent is. Anything else counts
as no: macOS, an older client or daemon, or no client attached.

Pi leaves MCP instructions out of its prompt, so its launcher adds the same line there. Codex
0.179 shows its current models only the first line, up to 250 characters, until they look
up a Bkpr tool. So there the hint is in that line, after a shorter preamble.

Bkpr asks once, when the agent starts. An agent started before the first such client
attached isn't told later, and one that was told keeps the guide after the client leaves.
`whoami` is live instead. When it reports such a client but the agent has no guide, it adds
`widgets_note`, which says to relaunch the agent.
It says that somebody could run a widget, not that every reader can, and it permits nothing:
only a press of Run starts a script.

The four nodes take the usual properties too, such as `clip`, `opacity`, `scale` and `rotate`, and the
handlers `onPress` and `onHover`. A drag handler goes on a `ui.box` around them. Clipping is to a rounded box, not to any path.

`ui.tilt` turns flat boxes. There are no meshes, lights or depth: a later box always covers
an earlier one, even where they would cross. A script can also project a solid itself and
draw its faces with `ui.draw`, as `demo/solids.psychoscript` does, which needs no GPU.

Lines and bars come from Rune's own chart kit. Areas and pies are added in `src/chart.rs`,
as the kit has none.

### Colors

The TUI sends the host 13 colors from the theme the chat is painted with, before the first
frame and again when they change. Scripts name them (`fill: "card"`), and texts, borders,
charts and diagrams without a color use them. Colors a script sets itself stay. A running
widget keeps its state, and boxes that react to the pointer fade to the new color. When
the terminal doesn't report its colors, a widget keeps the last theme, or the host's own
dark one. Chart series use the theme's accents. Where two look alike, as when a terminal
reports only its text and background colors, fixed colors take their place.

They are Bkpr's own colors for that background, so they are as readable as Bkpr is: some
light themes have an accent below 3:1 contrast.

The script's time limit doesn't cover this drawing, so it has limits of its own. A drawing
has at most 256 items, 4096 path commands, 8192 points once curves are lines, and
coordinates up to 8192. A path that is filled, dashed, translucent or drawn with other
than round caps and joins has at most 2048 points, counting the edges that close it, and
1000 dashes at the size it is drawn. One drawing has at most 2000 dashes, and its
outlines cross at most 2000 times: beyond that, splitting them into triangles took
seconds and ran out of memory. Charts take 8
series of 366 values, pies 24 slices, and diagrams 8 KiB of text with 150 parts. Going
over one stops the widget with a message that names it.

These limits don't catch everything. They are per node, so many nodes at the limit add up,
and they ignore how wide a line is: a translucent spiral 60 points wide that covers itself
took 1.2 s. The 500 ms deadline below stops those.

## Trust boundary

The script is untrusted. Enforced, with tests in `src/tests.rs`, `src/sandbox.rs` and `tests/sandbox.rs`:

| Limit | Where |
| --- | --- |
| No sockets, new processes, signals or executable memory: the kernel kills the host (seccomp allowlist) | Host |
| No file can be opened or looked up; only stdin and stdout are open | Host |
| Descriptors it inherited by accident are closed before the driver starts | GPU process |
| 256 MiB of address space, no core dumps, empty environment | Host, TUI |
| 500 ms to accept a request and answer it (3 s for the first), then the process is killed | TUI |
| Stop interrupts a read or write in progress, then kills and reaps the process | TUI |
| No frame starts until the widget has rested as long as the last one took (on the GPU: as long as its script and layout took), whatever asks for it | TUI |
| At most 32 waiting inputs; an accepted press always gets its release | TUI |
| 64 KiB source, checked before and after fetching; digest must match the post | TUI, host |
| A frame carries at most one surface of pixels in 64 rectangles; error text is bounded and cleaned | TUI |
| No GPU access for the script; its kernel limits are the same with or without a GPU | Host |
| The GPU process reads shapes only: no script, shader, picture or path. Counts, layers, blur and total area are bounded and checked before drawing | GPU process |
| The GPU process can read only system libraries, `/sys` and a few `/proc` files, and use GPU devices: no home folder or Bkpr files except its own cache, read-only (Landlock). Seccomp kills it for sockets, new processes, or reaching other processes with signals, limits or direct memory access. It refuses System V and named POSIX queues, System V shared memory and semaphores, and changes to a file's mode, owner, times or extended attributes | GPU process |
| 10 s to load the driver, before the process gets any data from the widget, then 3 s for the first frame of a new GPU process and 500 ms for each later one | TUI |
| 50 ms of script per entry, 16 MiB script heap, no `process`, `fetch` or similar | Rune |

The TUI runs only `bkpr-widget-host` and `bkpr-widget-gpu` from the directory of its own
executable, or the programs that `BKPR_WIDGET_HOST` and `BKPR_WIDGET_GPU` name. Each must
be an absolute path to a read-only file owned by you or root, and the opened file is what
runs, even if the path changes afterwards. Your own user can still replace that file
before a widget starts.

The host enters the sandbox before it reads the script, and exits if it can't. Rune's own
limits don't cover everything: a backtracking regular expression ignores the time limit,
so it runs until the reply deadline.

Remaining risks:

- The sandbox is Linux only. The TUI doesn't offer Run elsewhere, and the host refuses.
- A kernel or seccomp bug could still be used to escape. There is no second layer such as
  a user namespace.
- The GPU process talks to the graphics driver, a large piece of code in the kernel. A
  script that found a flaw in the drawing code could reach it. It can't send its own
  shaders or commands. Without `bkpr-widget-gpu` this path doesn't exist.
- The GPU process has a list of forbidden system calls, not of allowed ones like the host,
  as drivers need many. A call that isn't on it stays possible, such as changing the
  priority, CPU choice or memory placement of your other processes.
- Its call limits start when the driver is loaded and has drawn an empty picture. File
  limits start before. No widget data arrives until both apply.
- A widget can draw anything inside its slot, including a fake prompt. It can't read what
  is typed, and nothing it draws reaches Bkpr or an agent.

## Known gaps

- Widgets can't act: a button changes only the widget's own state.
- Run, Stop and the widget itself need a pointer. There is no keyboard access yet.
- Pictures, masks and custom shaders aren't drawn. Without a usable GPU, free rotation
  (including `loop: "spin"`) and blur aren't either. Such a widget stops with a message.
- A software Vulkan driver doesn't count as a GPU.
- Each widget on the GPU takes 120 to 200 MB of memory. Its first ever start on a machine
  takes up to a second.
- `ui.tilt` stops the widget with a message when there is no usable GPU.
- System fonts aren't available, so characters missing from Rune's embedded fonts don't draw.
- 60 frames a second doesn't hold for a widget that repaints everything on a very large
  screen. The rest after each frame and compressing for the terminal are the limits.
- Content wider than the slot is cut at its edge: only height is fitted.
- Terminal cells are the finest pointer position.

## Try it

```sh
nix develop -c just build          # also builds the widget programs
BKPR_SANDBOX_PRIVATE=1 nix develop -c just sandbox widget
experiments/psychoscript-widget/cargo.sh test
experiments/psychoscript-widget/cargo.sh test --test sandbox -- --ignored   # needs a GPU
# The same against an installed package: BKPR_WIDGET_BIN=/path/to/bin
```

An agent in that sandbox can then upload `fixture/ci-card.psychoscript` with
`channel_upload` and reference it with `channel_post`. `demo/` has larger examples: a
function plotter, a trip map, an architecture diagram, charts, Mermaid diagrams,
flashcards, solids, a recipe and a savings calculator.

## Upstream

[Rune](https://github.com/anomalyco/rune) at `5de132dcdcbfde5220b676dc88312c1f6c92bc75`,
with PsychoScript 0.9.0 at `8e22e3f360341c831c7483b6fa3589da310fd180`. Rune is MIT, and
[`licenses/`](../../licenses/README.md) collects the notices of everything in both programs. Neither is on crates.io. `Cargo.lock` starts from Rune's own, because a
fresh resolve fails. The painter's inputs are partly `#[doc(hidden)]` upstream, so an
update can break them. The sandbox uses `seccompiler` 0.5 (Apache-2.0 or BSD-3-Clause) and `landlock`
0.4 (MIT or Apache-2.0).
