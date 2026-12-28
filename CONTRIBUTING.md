# Contributing to Bkpr

Bkpr is a terminal-first multiplexer for projects, machines and coding agents.
The native `bkpr` and `bkprd` implementation replaces the Zellij-based prototype
and is not a compatibility track. The shared rules live in the documents linked
below; this file is the entry point, not another copy of them.

## Start here

- [`README.md`](README.md) covers installation, everyday workflows, keys and
  current limits.
- [`AGENTS.md`](AGENTS.md) is the shared engineering contract: product
  direction, architecture, code quality, performance, verification, and commit
  and release rules. Read it before a non-trivial change. [`CLAUDE.md`](CLAUDE.md)
  imports `AGENTS.md` for Claude Code, so edit `AGENTS.md` when shared rules
  change.
- Every crate in the root Cargo workspace has its own `AGENTS.md` with its
  responsibility, entry points, invariants and verification. Read the
  crate's file before editing that crate:
  - [`crates/bkpr/AGENTS.md`](crates/bkpr/AGENTS.md)
  - [`crates/bkpr-client/AGENTS.md`](crates/bkpr-client/AGENTS.md)
  - [`crates/bkpr-tui-framework/AGENTS.md`](crates/bkpr-tui-framework/AGENTS.md)
  - [`crates/bkpr-server/AGENTS.md`](crates/bkpr-server/AGENTS.md)
  - [`crates/bkpr-core/AGENTS.md`](crates/bkpr-core/AGENTS.md)
  - [`crates/bkpr-protocol/AGENTS.md`](crates/bkpr-protocol/AGENTS.md)
  - [`crates/bkpr-terminal-engine/AGENTS.md`](crates/bkpr-terminal-engine/AGENTS.md)
  - [`crates/bkpr-rfb/AGENTS.md`](crates/bkpr-rfb/AGENTS.md)
  - [`crates/bkpr-widget-client/AGENTS.md`](crates/bkpr-widget-client/AGENTS.md)
- [`docs/reference.md`](docs/reference.md) is the detailed reference for the
  CLI, remote sessions, harnesses, contracts, [build](docs/reference.md#build),
  [tests](docs/reference.md#tests), [issue board
  automation](docs/reference.md#issue-board-automation) and [packaging and
  releases](docs/reference.md#packaging-and-releases).
- [`docs/pane-first-mux/implementation-plan.md`](docs/pane-first-mux/implementation-plan.md)
  holds the implementation plan, dependency decisions and source ledger.
  [`engine-proof.md`](docs/pane-first-mux/engine-proof.md) and
  [`assessment.md`](docs/pane-first-mux/assessment.md) record historical
  evidence, not production acceptance.

If you use a coding agent, point it at `AGENTS.md` and the relevant crate
`AGENTS.md` before it edits. Those files are written for agents as well as
people.

## Vision and non-goals

Bkpr is terminal-first: a backend daemon owns panes, processes, canonical
terminal state and authoritative metadata, and clients project that state.
Harnesses keep their native UIs and interfaces; Bkpr integrates through their
own hooks, plugins, extensions and supported native APIs.

The current priority is usable local TUI parity with `main`; web, GUI and mobile
frontends are deferred and don't gate it. ACP support, a Zellij/WASI or other
compatibility backend, and replacing harness interfaces with a Bkpr-owned chat
UI or lowest-common-denominator protocol are non-goals.

The full direction, source-reuse policy, dependency rules and unresolved
decisions are in [Product direction and source
reuse](AGENTS.md#product-direction-and-source-reuse) and the [implementation
plan](docs/pane-first-mux/implementation-plan.md).

## Architecture and crate boundaries

The canonical package table and cross-crate rules are in
[`AGENTS.md`](AGENTS.md#architecture-and-crate-boundaries) and the
[implementation plan](docs/pane-first-mux/implementation-plan.md#agreed-cargo-workspace).

In short, backend state, authority and services live in `bkpr-core` (served by
`bkprd` from `bkpr-server`); `bkpr-protocol` carries shared wire types;
`bkpr-client` owns application state and interaction; `bkpr-tui-framework` owns
reusable layout, drawing, hit testing, presentation and output; `bkpr` calls
the client library in-process. Clients consume the protocol, never backend
internals. Read each crate's `AGENTS.md` before editing it, and extend the
owning implementation or shared component instead of adding a parallel path.

## Build and verify

Use the pinned toolchain and engine. From a checkout in the Nix devshell:

```sh
nix develop
export CARGO_TARGET_DIR="$PWD/target"
just build
just test
```

`just build` prepares or reuses the pinned Ghostty engine and builds both
executables; `just test` runs the workspace tests with it. `just run --help`
builds and runs `bkpr`. Direct Cargo commands need the prepared engine paths in
your shell (run `just build` once first):

```sh
export BKPR_GHOSTTY_VT_DIR="$(bash scripts/prepare-ghostty-vt.sh --print-prefix)"
export GHOSTTY_INSTALL_DIR="$BKPR_GHOSTTY_VT_DIR"
```

To build and run without entering the shell, use `nix develop --command just
run`. Without Nix, follow the direct commands and prerequisites in [Build from
source](docs/reference.md#build); don't substitute a system Ghostty. Each
checkout uses its own `target/`, and builds are bounded to eight jobs.

Use a [development sandbox](README.md#run-from-source) to keep test daemons and
sessions separate from your normal ones. `just sandbox NAME -- ...` runs Bkpr in
the sandbox; `just sandbox-stop NAME` stops that daemon and deletes the
sandbox's saved state, and `just sandbox-clean` removes all sandboxes in the
current runtime directory. Harness CLI examples also need the optional
[harness-testing shell](docs/reference.md#harness-testing-shell).

After related edits, run the checks that cover the change:

- `just test` or `cargo test --locked --workspace` for workspace tests.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` for
  all-target strict Clippy.
- `cargo fmt --all -- --check` for formatting.
- An actual changed-path smoke.

See [Development and verification](AGENTS.md#development-and-verification) and
[Tests](docs/reference.md#tests) for the full rules, including terminal-surface
verification, fixture isolation and artifact cleanup. Documentation-only
changes don't require rebuilding the runtime. Include the commands you ran and
their results in the pull request.

## Commits and pull requests

- Work on a topic branch in your own worktree and open a pull request against
  `main`. Don't commit or push directly to `main`.
- Use [Conventional Commits](https://www.conventionalcommits.org/) and follow
  [Commits and releases](AGENTS.md#commits-and-releases) for breaking-change
  markers and release rules. Pull requests are squash-merged as one
  Conventional Commit.
- Explain what changed and why, and include verification. Link the issue with
  `Closes #N` when the pull request completes it. For an issue that spans
  several pull requests, a maintainer can add `Tracks #N` on its own line so
  the first merge doesn't close it; see [issue board
  automation](docs/reference.md#issue-board-automation).
- Don't merge your own pull request without maintainer direction. Update the
  owning `AGENTS.md` when a change alters shared or crate-specific guidance,
  and keep this guide pointing at it instead of copying rules into it.

Packaging and release-workflow details are in [packaging and
releases](docs/reference.md#packaging-and-releases).

## Issues

Write issues so a reader can reproduce the problem before reading a proposed
fix. Lead with the symptom.

- Start with what happened and what you expected. Then give the smallest
  reproduction: the exact `bkpr` command or UI steps, plus the Bkpr build or
  commit, OS and architecture, and the terminal and harness when relevant.
- Add logs, screenshots or a trace only as needed. Remove credentials, tokens,
  private paths and conversation content before posting.
- For a feature request, describe the workflow problem and what is missing
  before proposing a design. Note if it touches a non-goal or existing contract
  from [`AGENTS.md`](AGENTS.md#product-direction-and-source-reuse) or the
  [implementation plan](docs/pane-first-mux/implementation-plan.md).
- Search existing issues and link related ones.
