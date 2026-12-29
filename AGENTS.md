# Engineering guidelines

## Product direction and source reuse

The native implementation replaces the previous Zellij-based Bkpr. It isn't a compatibility track. Don't maintain a Zellij/WASI backend, preserve obsolete interfaces or keep old tests passing for their own sake.

The previous implementation in Git history and the retained `calops/bkpr-zellij` fork are source material, not specifications. Inspect their relevant code when a subsystem comes into scope. Reuse coherent useful pieces, refactor weak boundaries and replace designs where better ones fit. Keeping useful code immediately is fine; retaining disconnected legacy trees isn't. Record source revision/path and preserve applicable license notices when copying substantial code, including Zellij's MIT notice.

The near-term delivery priority is usable TUI feature parity with `main`, in a coherent order: launch/restart and pane/workspace lifecycle, navigation/splits/resizing, scrollback/selection/copy/paste and action discovery before finishing-level forge/CI metadata or remote endpoints. Existing native harness and shared agent services retain their authority/lifecycle boundaries. Reuse or redesign main's relevant code against the new backend; parity does not require old APIs or implementation plumbing. Web, GUI and mobile frontends are deferred. Keep client/backend boundaries independent, but do not make another frontend or remote transport a prerequisite for a usable local TUI.

Bkpr is terminal-first, including future web and mobile clients. Harnesses own their interfaces and bespoke features; preserve those interfaces rather than normalize them into a Bkpr-owned chat UI. ACP support is an explicit non-goal. Integrate each harness deeply through its own hooks, plugins, extensions and supported native APIs. Attention, review and diagnostic surfaces supplement the native interface; they do not replace it or require a lowest-common-denominator harness protocol.

Use maintained dependencies for terminal emulation, PTYs, codecs, networking/authentication, storage and UI infrastructure. Own Bkpr's agent/harness behavior, lifecycle, metadata and authority policies. Don't maintain a parallel generic SDK when an upstream library fits. The engine adapter uses the pinned `libghostty-rs` safe/sys pair in `vendor/libghostty-rs`; `UPSTREAM.toml` records its exact native ABI and separable dependency patch. Contribute narrow reusable gaps upstream where practical. Updates must reproduce the dependency patch and pass SDK plus product acceptance; never mix arbitrary system Ghostty with the checked Rust declarations.

Before sizeable custom implementation, proactively inspect existing dependencies and research well-maintained, widely used crates addressing the problem. Compare actual feature coverage, maintenance, licensing and performance/architecture fit before choosing to build. Reuse suitable components even when Bkpr-specific integration remains; lack of a complete drop-in is not grounds to recreate a subsystem. Prefer contributing narrow reusable gaps upstream. Trivial glue may stay internal. Record the dependency decision and evidence with the work; don't present generic terminal/UI machinery as necessarily product-owned.

The implementation plan and source ledger are in `docs/pane-first-mux/implementation-plan.md`. Historical experiments record evidence, not production acceptance. Distinguish implemented behavior, agreed design and unresolved decisions.

## Code quality and crate guidance

Maintain a short `AGENTS.md` in each first-party crate as it comes into scope: actual responsibility/dependency boundaries, important entry points, ownership/lifecycle invariants, non-obvious pitfalls and relevant verification. Keep shared standards here, not copied into every crate. Before editing a crate from a root-launched session, explicitly read its local guidance if present; descendant files are not automatically injected. Omp task subagents filter `AGENTS.md`, so pass the relevant crate contracts explicitly in their task context.

Every public entity needs a concise Rust doc comment stating its consumer-facing meaning or contract, including relevant constraints, errors, panics or safety requirements. Keep design rationale and rejected alternatives out of API docs; retain useful rationale in crate guidance. Don't hand-edit generated/vendor code; address generator-owned documentation at its source.

Prefer self-explanatory code. Comments are a last resort for unavoidable non-obvious complexity or an optimization that cannot be understood locally; don't narrate the code. DRY is paramount: extract abstractions for real duplication and a stable shared responsibility, with concrete consumers. Don't merge similar-looking code with different semantics or build unused generic frameworks.

- **Reuse the existing implementation for the same responsibility.** Before adding behavior, find its current owner and extend that code rather than creating a parallel path. Share rules, lifecycle handling and presentation where their contracts match. Keep different responsibilities separate even when the code looks similar.
- **Use the same components throughout the TUI.** A button, dropdown, consent dialog or split must use the shared component end to end, including its layout, hit testing, keyboard and mouse interaction, and fancy/plain rendering. Reusing only geometry or strings is not enough. If the component cannot represent a real use case, extend it in `bkpr-tui-framework` and migrate the relevant callers rather than building a screen-specific substitute.
- **Keep policy, interaction and rendering in their owning layers.** The backend owns authority and durable state; the client owns application interaction and projection; the framework owns reusable UI behavior and presentation. Apply the same separation within every crate. Extract only what has a clear shared contract, and don't move product policy into infrastructure to make reuse easier.

Review dependency maintenance, licensing, feature selection, transitive version duplication and compilation costs. A popular substantial crate is not unsuitable merely because its dependency tree is large; don't replace a good library with custom infrastructure to reduce a count. Justify dependency changes with actual capability, architecture and build/performance evidence.

## Architecture and crate boundaries

The backend owns panes, their processes/PTYs, canonical terminal state and associated authoritative data independently of attached clients. Displaying a pane doesn't own its lifetime or change backend workspace membership. TUI, GUI, browser and mobile clients may project the same state differently; a mobile view may show one pane without sidebar chrome.

Backend ownership is hierarchical: each workspace belongs to exactly one session and owns its terminals/windows/layouts. Authoritative window layouts reject panes from other windows or workspaces. Closing the last terminal, including normal shell exit, closes its workspace; closing the last workspace closes its session. Detach and layout-only removal remain nonterminating, and an initially empty headless server is not a last-workspace-close transition. These rules are enforced locally. Cross-session/remote workspace routing is separate work: references must permit normal use through the owner, including input, creation, layout changes and closure, not just display. Assume the same user without an additional permissions framework; preserve OS/process-bound authentication. Merged or selected-pane client compositions never change ownership.

One long-lived `bkprd` per host/OS user owns multiple independent sessions. Closing a session, including the last one, retires only its resources and attached clients; it never shuts down the host daemon. Zero-session daemons remain idle and accept new sessions until explicit host shutdown. Separate private fixture namespaces do not authorize one production daemon per session. Keep host incarnation, persistent session identity and session runtime instance distinct; session-scoped endpoints, takeover, input, capture and reconnect authority must not leak across local or remote attachments sharing a daemon. User-notification workers belong inside this host daemon, independently of session and frontend lifetime; their agreed plan is in `docs/notifications.md`.

The workspace uses these packages. Keep implementation boundaries real, without empty crates, compatibility aliases or old combined prototype trees. Some responsibilities describe future domains, not features already exposed by the current executables.

| Package/crate | Kind | Responsibility |
| --- | --- | --- |
| `bkpr` | Executable | User entrypoint, utilities, connection/bootstrap and frontend selection. Opens the terminal client by default. |
| `bkpr-client` | Library | Bkpr-specific terminal application: navigation, workspace/sidebar/popup content, interactions and daemon communication. |
| `bkpr-tui-framework` | Library | Reusable terminal drawing/composition framework, including rich/plain presentation and terminal scene surfaces. |
| `bkpr-server` | Executable package | Produces `bkprd`; daemon startup, configuration and backend service orchestration. |
| `bkpr-core` | Library | Pane lifecycle, multiplexing, workspaces/layouts, harnesses, agent communication, Git/CI/project metadata, persistence/recovery and authority. |
| `bkpr-protocol` | Library | Shared identities, requests/responses, events, capabilities, errors and canonical scene types. No frontend or backend implementation dependencies. |
| `bkpr-terminal-engine` | Library | Backend terminal-emulation adapter: ingest application output, extract canonical state, encode input and expose terminal effects. Not a frontend renderer or PTY manager. |
| `bkpr-rfb` | Library | Headless RFB viewer: decode a connected stream into a bounded framebuffer, report completed updates and send typed input. No workspace policy or rendering. |
| `bkpr-widget-client` | Library | Client side of chat widgets: find and start the sandboxed programs, ask for frames, check replies and pace them. No UI framework or placement. |
| `bkpr-unix` | Library | Typed Unix process ownership, peer identity and descriptor waits shared by the backend, clients and command-line programs. No product policy. |

- Separate crates don't require separate processes. `bkpr` calls its client library in-process; `bkprd` runs separately. Utility commands don't initialize drawing or require a TTY. Starting the local daemon on demand doesn't make the client its lifetime owner.
- Clients consume the protocol, not backend implementation internals. Keep workspace, harness, broker and metadata services in the backend. Focus, viewport, terminal capabilities and consent presentation are client-local concerns. Frontend annotations can't overwrite backend facts.
- Remote hosts run their own server. Execution and authoritative data stay on the owning endpoint. Authentication, enrollment, permissions, framing and reconnect behavior are explicit contracts, not consequences of opening an SSH connection.
- Harnesses, Git/CI, recovery and storage start as modules in the appropriate library. Extract more crates only for concrete shared consumers, independent interfaces or dependency boundaries. Add a GUI client when implemented, not as a placeholder.

## Responsiveness is a product requirement

Performance is part of every design and implementation decision, not a cleanup phase. Startup, first input, typing, navigation, popup opening, resizing, pane switching and reconnect must feel snappy. Check tail latency and behavior under load, not only average throughput or an idle demo.

Optimize equivalent behavior autonomously. Any proposed performance compromise that changes supported features, visual quality, metadata freshness, consistency, durability, input behavior or materially changes resource requirements must be discussed with the user before implementation. Present the measured problem, options, expected benefit and costs, and a recommendation. Record the agreed decision. Don't silently remove features, lower fidelity, throttle interaction, serve stale data as fresh or defer required work merely to make a benchmark look faster. Already agreed capability-based decorative fallbacks aren't permission to disable supported features for speed.

### Critical paths and scheduling

- Don't put filesystem scans, Git/provider work, process inspection, network calls, image decoding/rasterization or storage I/O on the frontend input/render path or a global backend lock. Schedule expensive work outside those paths and publish results.
- A slow pane, client, endpoint, provider or clipboard-consent callback must not stall unrelated panes or interaction. Bound work per turn, preserve fairness and keep cancellation responsive. Model synchronous foreign callbacks honestly with pane-local isolation or supported continuations.
- Preserve input order and exact delivery semantics under load. Prioritizing interaction doesn't authorize reordering PTY bytes, dropping control events or replaying ambiguous mutations. Apply explicit backpressure and report rejection/acceptance truthfully.
- Prefer push events, invalidation and subscriptions over recurring polling. Coalesce redundant refresh/repaint work without losing lifecycle events, grants or receipts. Timers need a concrete deadline/refresh purpose; don't add sleep-based readiness, busy waits, periodic forced redraws or speculative prefetch to hide a defect.
- Keep startup dependencies minimal. Unrelated endpoints, cold provider caches and decorative assets must not serialize basic local interaction. Show honest loading/offline states. Don't claim input readiness before input works.

### Allocation, rendering and transport

- Avoid needless allocation, copying, serialization and repeated computation, especially per key, cell, frame or subscriber. Borrow or share immutable data where it fits; don't clone full scenes/scrollback or expand image formats for convenience. Measure before adding a complex optimization.
- Cache expensive stable work at the right ownership boundary. Define keys, generation/invalidation, bounded memory and eviction. Don't recompute layout, styles, glyph/image resources or project metadata on unchanged input. Don't retain unbounded caches, tasks, queues, histories or disconnected-client resources.
- Plan composition and damage before output. Repaint changed regions, preserve complete wide/combining glyphs and update image placements/resources without unnecessary retransmission. No timer-driven full-screen repaint for static content. Use a full snapshot/redraw when actually required by initialization, recovery or invalidation, not as the default cost of every event.
- Carry resource identities/generations and meaningful revisions through the protocol. Avoid resending unchanged frames or image bytes to every client. Bound parsing, decompression, encoding and queue costs before allocating; sample only visible image regions where possible.
- Treat bytes and round trips as costs, especially over SSH. Batch related updates and terminal writes without delaying interactive work or violating protocol boundaries. Don't build multiple parsers, render loops or competing scene caches to work around an unclear interface.
- Idle work should be quiet. Stop hidden decorative animation and unnecessary refresh work; an idle application shouldn't burn CPU or wake all panes. Reuse the agreed visibility and scheduling model rather than inventing a second one for each feature.

### Performance evidence

For a change that can affect responsiveness or resource use, exercise the actual path with a reproducible workload. Include cold/warm startup, sustained output, full-screen editor redraws with syntax/styles, many panes/views, large scrollback/images, resize bursts, slow consumers and remote latency as relevant. Sparse typing doesn't establish full-screen responsiveness. Compare repeated navigation and bursts at representative large dimensions, not only one settled frame. Don't require the full matrix for unrelated edits.

Choose measurements that match the user-visible concern: input-to-presentation latency, time to usable UI, frame time/damage, CPU, allocation count, memory growth/peak, idle wakeups, transport bytes or round trips. Distinguish queue acceptance, parsing, frame submission and actual presentation. A protocol ACK isn't proof that pixels appeared.

Physical readiness must cover the expected complete content. A stable black frame, first glyph, submitted frame or cached screenshot isn't a valid reference. Acquire immutable full-frame references after content readiness, and timestamp presentation independently of VT replay or expensive controller analysis.

Record build mode, versions, workload, dimensions, environment and raw evidence. Compare equivalent configurations; don't compare a debug baseline to an optimized candidate or hide tail spikes behind averages. Establish budgets from measurements and agree meaningful product targets with the user rather than invent arbitrary guarantees. Keep controlled benchmarks separate from correctness tests; avoid flaky wall-clock assertions in the ordinary suite.

Don't stop at a plausible performance explanation. Profile the bottleneck, change the responsible layer and observe the result. Never weaken authorization, ownership, exact clipboard bytes or truthful durable acknowledgements to meet a latency target. If the desired behavior and performance conflict, discuss it instead of quietly choosing which requirement to break.

## One frontend composition framework

Application components describe the UI once through `bkpr-tui-framework`. The framework handles fancy/plain presentation from observed terminal capabilities and user preferences. Sidebar, panes, popups and decorations share layout, clipping, ordered layers, hit testing, cursor policy, damage and one coordinated output path.

`bkpr-client` contains no rendering logic by default. It owns Bkpr-specific state, semantic composition (what belongs where), commands and event-to-action policy. Drawing, layout mechanics, visual styling, presentation fallback, clipping and hit geometry belong in `bkpr-tui-framework`. Any exception requires a concrete, documented justification.

Evaluate Ratatui or another maintained foundation underneath this boundary. Don't leak competing framework/pane/image render loops into application code. The framework presents backend scenes; it doesn't reparse pane output into a second terminal emulator.

For every UI component, callers declare content, semantic intent, actions and interaction state once. Callers must not branch on plain/fancy mode or supply mode-specific styles, glyphs, borders or materials. The top-level TUI sets the active presentation mode on the attached frontend's shared render context and updates it when the preference changes; it is not process-global. Components consume that context automatically. The framework chooses and renders the presentation from the shared theme, capabilities and preferences, keeping geometry and hit regions consistent across modes. Extend the shared component when it cannot express the requested behavior.

Use terminal-default colors and confirmed per-client capabilities, not a fixed theme or guessed RGB support. Decorative graphics may fall back to characters; meaningful unsupported content needs an honest indication. Keep fallback behavior coherent and user-selectable where appropriate, not a separate application implementation. Fancy presentation must not steal input, move the application cursor or add needless redraws when nothing changes.

## Product facts and authority

- Harness semantic status comes from OSC 7501 or the authenticated native status outlet. Only explicitly approved integrations may use the outlet; no current built-in adapter uses it after OpenCode 1's retirement. Native status is volatile and bound to the launch, exact conversation/binding generation, originating OS process and retained connection. Revocation, replacement and EOF withdraw only that enrollment's observation. Never infer semantic status from titles, output, progress or process presence. Title/CWD/process observations and notification readiness remain separate facts.
- OpenCode targets V2; do not maintain the retired V1 adapter. The approved interim managed integration uses native `--standalone` with launch-local authority, not the detached shared service. Preserve explicit external-server/native unmanaged launches. Shared-service agent identity, workspace placement, authentication and process ownership remain separate research; never weaken pane-ancestry checks or descendant cleanup to support them.
- Input, sizing, clipboard and control permissions are distinct. Latest eligible visible attachment owns size unless pinned; input-read-only isn't itself a sizing policy. Unknown ownership/context fails closed.
- Clipboard transport belongs to the native backend/client boundary. Preserve exact MIME bytes and framing. Replies never become keyboard input. Grants bind to their original pane, client, selection and offer; expiry, malformed transfers or disconnect never fabricate contents.
- Agent identities are authenticated and launch-scoped. Discovery, registration, conversation binding, subscriber readiness, durable acceptance, wake, read and processed acknowledgement are distinct. Prefer native steering where supported; never type peer delivery into PTYs or blindly replay ambiguous input/wakes.
- Durable storage failure must not produce successful-looking acknowledgements. Recovery doesn't persist tokens or terminal contents or adopt an exited launch's inbox. Terminal history persistence needs its own explicit privacy/storage policy.
- Associate repositories with foreground CWD and canonical common Git identity; worktrees have independent HEADs. Keep actual checked remote/PR commits distinct from local HEAD. Don't fetch merely for UI or query providers per redraw; respect batching, spacing/backoff and the user's active account.
- Normal execution doesn't change profiles, credentials, persistent third-party settings or GitHub accounts. Explicit integration installation preserves unrelated settings and refuses conflicts. Installation acts on the machine/account where invoked, not silently on a remote endpoint.
- Authenticate managed capture from the connected process's OS identity, birth and verified pane ancestry, not claimed environment IDs or PIDs. A live native conversation binding is not semantic harness status or communication readiness. Revoke exited/replaced authority, hide background facts and reject delayed callbacks from retired launches.
- Process observations use a shared off-path sampler; status-only events must not scan processes, clone full scenes/registries or open hidden views. Use a fresh ownership barrier before reaping a pane root. Live recognition, status and capture grants do not belong in durable layout records.
- Inspect fixture command entrypoints before running them: user-profile wrappers may fetch credentials or source host-global shell configuration despite isolated HOME/XDG. Use verified native executables and private supported configuration, never approval caches or automatic consent.
- Agent subscriptions have their own bounded transport admission and cancellation; idle cancellation checks must not repeat process ancestry scans or walk retained message histories. Readiness belongs to the current receiver generation, not any old waiter from the same launch.
- Preserve durable wake outcomes independently of read/ack/expiry and recipient retirement. Native APIs returning void do not establish queue acceptance. Authenticate originating relay clients as well as the supervisor; a copied same-user relay token alone is not launch authority.

These are product constraints, not an obligation to copy old APIs, storage formats, schedulers or implementation tests. Improve designs without confusing observations, authority and presentation.

## Development and verification

Use `nix develop`, incremental Cargo artifacts and the native instructions in README. No Zellij/WASI build or deleted implementation's regression suite is required. Run coordinated native checks after related edits: workspace tests, all-target strict Clippy, formatting and an actual changed-path smoke. Documentation-only changes don't require rebuilding the runtime.

Use this checkout's own `target/` for Cargo artifacts and native prerequisites. Don't share another checkout's Cargo target or discard incremental artifacts. Keep builds bounded to eight jobs rather than consuming every host core. Builds and fixtures must not mutate sibling checkouts, installed programs or running user sessions. Preserve a known-good executable outside build output when a live fixture needs it; shared-cache public-output isolation is no longer required. This is operational safety, not a compatibility architecture.

Use incremental debug builds for ordinary development, functional smoke tests and feature verification. Build release only for active performance measurements or an explicit user request, not as a routine smoke-test artifact. When preserving live executable paths through private output mounts, serialize Cargo work: a concurrent host check can relink public debug binaries and invalidate the preservation guard. Permission-sensitive runtime tests run as the actual host user, not inside a rootless build namespace.

Start native workflow and acceptance checks with `just sandbox`, including upgrades from an older version (`BKPR_SANDBOX_BIN`, then `just sandbox-upgrade`). Set `BKPR_SANDBOX_PRIVATE=1` to keep personal credentials, config, `PATH` and shell startup files out, and stage fake harnesses in the sandbox's `private/bin` before opening it, as the README shows. If the recipe can't do what a check needs, extend it and its `scripts/sandbox-*` helpers instead of assembling another isolated runtime. Keep the exact commands with the evidence. This doesn't replace unit tests or the Android emulator checks.

Fixtures use isolated HOME/XDG, private sockets, explicit owned process identities and fake local providers. Never call real model/provider services, change user profiles, auto-grant approvals or operate on live sessions for smoke tests. Verify affected input, pointer, resize, focus, cursor, graphics and clipboard behavior on the actual terminal surface. Retain useful evidence under `target/smoke/`; clean up owned processes and temporary files.

Keep procfs, verified Linux process-birth and subreaper helpers/tests Linux-only. Don't weaken production ownership checks for portability. Use private fixture roots, no process-global environment mutation, and nonblocking PTY reads rather than assumptions about portable byte counts.

In shared-process library tests, use `SpawnSpec::isolated_process = false`. The true mode grants a dedicated single-pane owner all of its adopted children; using it in a parallel test host can kill or reap another fixture's processes. Reserve it for an explicitly isolated subprocess fixture.

Tests should catch consumer-visible behavior, boundaries, state transitions and failure cases. Don't pin source text, incidental defaults, copied values or wrapper forwarding. Remove obsolete mechanism tests rather than rewriting the architecture to satisfy them.

## Commits and releases

Use topic branches and linked GitHub PRs against `main`. Don't commit or push directly to `main`. Coordinate before switching a shared checkout and use separate worktrees for concurrent changes. Include verification in the PR and don't merge without explicit user direction. Assign new implementation issues to milestone `1.0` unless the user specifies another milestone.

Use Conventional Commits. Mark actual breaking changes with `!` and a `BREAKING CHANGE:` footer. Don't label maintenance as a feature merely to force a release. Automatic releases stay in `0.x`; changing to `1.0` requires deliberate user approval. Don't publish experimental builds as production-ready or retain obsolete release plumbing as a successful no-op.

Release CI builds the native product and its independently cached engine for x86-64 Linux, ARM64 Linux and ARM64 macOS, using the existing `bkpr` Cachix cache. Keep the engine dependency closure pinned and sandbox-offline; don't substitute the networked developer preparation helper inside a package build. Package matching `bkpr` and `bkprd` together and select `bkpr` as `meta.mainProgram`. Local compilation stays bounded to eight jobs, including explicit packaging/release builds.

Keep self-contained nixpkgs-style recipes under `nix/packages/bkpr/` and `nix/packages/libghostty-vt/`. Released defaults pin source and Cargo hashes; the flake overrides only checkout inputs. Don't require the devshell's custom Rust toolchain or repository-relative vendor files to use a copied recipe. Copyability is not upstream acceptance: review the official Zig binary fallback, native patch and maintainer metadata before a nixpkgs submission.

Use one build/cache/publication workflow graph, with manual version/tag creation as a separate entrypoint. Linux distribution is Nix-only; macOS also gets an unsigned Apple Silicon `.pkg` from the same build. Don't generate disk images, tarballs or Debian packages. All three platform builds, packaged executable loader checks, the mobile and release script tests, and the clean Mac install check (for release tags) gate tagged release publication and `unstable`. Branch dispatch never publishes assets or advances `unstable`. Leave previously published release assets unchanged.
