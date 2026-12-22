# Native harness usage sources

Research and implementation evidence for
[#210](https://github.com/calops/bkpr/issues/210). Native limits are
provider/account facts, not token-cost estimates or semantic harness status.
Observe existing native traffic first. The user also approved supported native
read-only quota APIs, including provider requests made by those APIs. Never issue
model requests, scrape credentials, parse PTYs, or invent missing windows.

## Supported native surfaces

| Harness | Passive source | Reported limits | Missing facts and constraints |
|---|---|---|---|
| Codex | Existing private app-server TUI proxy | `account/rateLimits/updated`; responses to the TUI's own `account/rateLimits/read`, including `rateLimitsByLimitId`, primary/secondary windows, spend limits and credits | Notifications are sparse and lack account identity. Correlate native reads per connection and selected thread/provider. The current collector issues no additional native request. |
| Omp | `after_provider_response`; native `AuthStorage.usage.reports({signal})` | Existing native headers; every configured provider/account report, with all independent scopes/windows | The user approved native provider-pool reads as-is. Native credential IDs are source-local, not global account IDs; unknown current-account attribution remains unknown. |
| Pi | `after_provider_response` extension event | Native response headers, including error/retry responses where supported | No account identity in this event. Coverage depends on provider/transport. Current native API also exposes `provider_stream_event`; session token totals are not allowances. |
| Claude | Data-only native plugin mod: `$.session.usage()` and `session.measure` | Native `rateLimits` with kind, percentage used and optional reset instant | Plain usage consumes no model tokens. Ordinary user mods cannot read `$.session.identity()`; keep account identity unknown. Native 2.1.332 empty and fake-provider nonempty windows proven separately by the coordinator. |
| Antigravity | Standalone `agy usage --json`, minimum 1.5.28 | Native quota buckets, remaining quantities, reset instant and optional account metadata | The minimum avoids fabricated missing counts as zero. Never send `/usage` as a prompt. |
| OpenCode 2 | Native TUI `ctx.client.experimental.usage.limits({location}, {signal})` | Console budgets, conditional per-model caps and every Go meter | Read the actual selected native session location. The native workspace identifies the report within a launch, not the member across launches. No private URLs, credential access, or footer change. |

## Source ledger

- Codex inspected revision
  [`d87c8990222a2310c8bd40ab4b0af1976b561331`](https://github.com/openai/codex/tree/d87c8990222a2310c8bd40ab4b0af1976b561331):
  `codex-rs/app-server-protocol/src/protocol/v2/account.rs`,
  `app-server/src/request_processors/account_processor.rs`,
  `backend-client/src/client/rate_limit_resets.rs`, and
  `tui/src/app/{background_requests,account_status,app_server_events}.rs`.
  Preserve native bucket identity and duration; primary does not imply five hours.
  Quota identity uses the exact native `accountId`, or a correlated read's
  already observed `workspaceRouting.chatgptAccountId` in the same auth
  generation. A proven subscription without either gets an opaque launch- and
  generation-local observation key, never an email-derived account identity.
  Routing ownership was checked at
  [`eddf6d54f2ba8a7599ceab8b80fbfef077a5dcb6`](https://github.com/openai/codex/blob/eddf6d54f2ba8a7599ceab8b80fbfef077a5dcb6/codex-rs/app-server/src/request_processors/account_processor/workspace_routing.rs#L587-L602).
  `account/updated` with unknown/missing reason retires the association and pending
  reads; same-owner `workspaceRoutingReady` is metadata, not an auth change.
  Rate-limit notifications have no auth-owner fence and may originate from older
  threads. After an auth change they cannot replace or refresh the new account,
  even after its first correlated quota read. Subsequent attributable native
  reads still work; no extra polling is added. Reconnect retires old correlations
  and local keys. An identity read never relabels an older anonymous measurement.
  Never inspect login data.
- Omp inspected revision
  [`0a7b644cc724bbedf7273f5e36fa2a56642b037b`](https://github.com/can1357/oh-my-pi/tree/0a7b644cc724bbedf7273f5e36fa2a56642b037b):
  `packages/coding-agent/src/extensibility/extensions/types.ts`,
  `packages/ai/src/{types,usage,auth/usage}.ts`, and
  `packages/ai/src/usage/{claude,openai-codex}.ts`.
  The pure `parseClaudeRateLimitHeaders` and `parseCodexRateLimitHeaders` exports
  normalize existing headers without fetching. `AuthStorage.usage.reports()`
  fetches normalized provider reports using native authentication and cache
  policy; it is not a passive cache read.
  Native `sessions.sticky(provider, sessionId)` supplies the actual credential row;
  configured aliases use native `usage.providerFor`. Merged rows retain the exact
  known account binding, while conflicting bindings remain provider-only rather
  than choosing the first row. Missing sticky identity never means first account.
  In [19.6.1](https://github.com/can1357/oh-my-pi/blob/5ab17fa19e9128932c8cf8a923704e82870fd913/packages/ai/src/auth/usage.ts#L798-L933),
  stored probes can add a native `metadata.credentialId`; merged reports can
  retain `credentialIds`. Local, broker-owned and lent reports may occur in the
  same response without a per-report store identity and credential generation.
  Runtime, configuration and environment-only Go probes lack a row ID, and
  [Go's own report](https://github.com/can1357/oh-my-pi/blob/5ab17fa19e9128932c8cf8a923704e82870fd913/packages/ai/src/usage/opencode-go.ts#L169-L178)
  identifies the plan and endpoint, not the credential. Unverified measurements
  stay launch-separated except for the explicit Omp OpenCode Go fallback in
  Publication requirements; Bkpr doesn't inspect credential stores. An opaque
  native credential tag is tracked in
  [Omp #22995](https://github.com/can1357/oh-my-pi/issues/22995).
  Since 19.8.9, `after_provider_response` includes the signing `credentialId` and
  the request's model in `ctx.model`. AuthStorage can skip recording those headers,
  so the ID proves the account but not that its report has the measurement. When
  exactly one report has the ID, with one account scope, Bkpr adds the response to
  that account: a newer value updates the window with the same native limit ID and
  duration, and missing windows are added. If that native window is repeated or has
  a narrower scope, the whole response stays separate. Unsigned, conflicting or
  unreported responses stay separate, unattributed rows. An unused Codex slot, sent
  as 0% without a duration or reset, isn't a measurement; Codex's own client
  [ignores it](https://github.com/openai/codex/blob/main/codex-rs/codex-api/src/rate_limits.rs) too.
  Native [banked-reset details in 19.2.1](https://github.com/can1357/oh-my-pi/blob/v19.2.1/packages/ai/src/usage.ts#L74-L144)
  provide `availableCount` and per-credit `expiresAt`; redemption cooldown and
  ordinary quota refill are separate facts. One typed reset inventory retains
  the native count. Aggregate next expiry is unknown unless the supplied credit
  counts cover that inventory and every remaining credit has a valid timestamp.
  The [Codex listing](https://github.com/can1357/oh-my-pi/blob/v19.2.1/packages/ai/src/usage/openai-codex.ts#L760-L782)
  supplies one reset per available record without a `remainingCount`.
  Redemption eligibility, cooldown and individual credit facts remain in details.
  Elapsed expiry never decrements the observed count. The native API may retain
  an older credit listing inside a newer quota report and exposes no listing
  measurement time; do not claim a fresh credit listing from `fetchedAt` alone.
- Pi maintained source:
  [extension types](https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/src/core/extensions/types.ts).
  `AfterProviderResponseEvent` contains only `status` and `headers`;
  `ModelSelectEvent` reports the selected native model.
  Pinned Pi 1.5.2 exposes both events. Pinned Omp 18.19.0 exposes response metadata
  but no `model_select` extension event: observe `ctx.model` at supported root
  session/turn/prompt callbacks, without claiming an immediate idle-picker event.
- Claude first-party [mods overview](https://code.claude.com/docs/en/plugins/mods/overview.md),
  [mods reference](https://code.claude.com/docs/en/plugins/mods/reference.md), and
  [published native mod declarations](https://github.com/anthropics/claude-code/blob/main/mods/types/claude-code.d.ts).
  Mods are default-on since 2.1.287. Plain `$.session.usage()` and pushed
  `session.measure` expose native quota data without a second CLI process.
  Ignore context/cost-only changes when retaining quota observation timestamps.
  `$.session.identity()` requires organization-managed permission; do not bypass it.
  Claude documents [separate config directories for separate Claude.ai logins](https://code.claude.com/docs/en/authentication#log-in-with-multiple-accounts).
  Usage observations can carry an opaque local profile key for the canonical
  `CLAUDE_CONFIG_DIR` (relative paths use the launch directory), or `~/.claude`
  when no override is set. This isn't a provider account ID: logging into a
  different account in the same directory doesn't create a new profile, and the
  same login in two directories doesn't merge them. Unresolved directories,
  known alternate authentication and enabled provider overrides don't get a
  profile key.
- Antigravity first-party [standalone usage command](https://antigravity.google/docs/cli/commands/usage/),
  [settings schema](https://antigravity.google/schemas/v1/settings.json), and
  [changelog revision `65aa749fb1cb7ac54563d2318a90a5db063c3770`](https://github.com/google-antigravity/antigravity-cli/blob/65aa749fb1cb7ac54563d2318a90a5db063c3770/CHANGELOG.md).
  The launch-owned collector requires 1.5.28: earlier releases fabricated zero
  for unknown quantities. It checks the native version before invoking only
  `agy usage --json`; it never uses prompt-mode commands or footer callbacks.
  The native grouping, explicit zero, unknown counts, and epoch-reset sentinel
  are corroborated by a [recorded 1.5.22 standalone response](https://github.com/pingdotgg/t3code/blob/main/apps/server/src/provider/antigravityUsageLimits.test.ts).
  That older recording is schema evidence, not acceptance of its quantities.
  Missing account identity and selection remain unknown. Native fractions take
  precedence over counts, with simultaneously supplied counts retained in notes.
  Private native 1.5.6 and 1.5.28 launches verified minimum-version and unavailable
  publication through managed and installed paths. Authenticated nonempty native
  quotas remain unproven.
- OpenCode inspected revision
  [`60350127951e223fb40a171d79637b4993468de2`](https://github.com/anomalyco/opencode/tree/60350127951e223fb40a171d79637b4993468de2):
  `packages/{schema,core}/src/usage-limits.ts`,
  `packages/protocol/src/groups/usage.ts`, and
  `packages/plugin/src/promise/{plugin,aisdk,event}.ts`.
  Console Go exposes rolling/weekly/monthly meters; budgets expose monetary
  caps, scopes and model sets. Members of one workspace can have different Go
  allowances and per-member budgets. The local endpoint's implementation fetches both
  vendor endpoints; that native read-only operation is now explicitly approved.
  A missing native quota API reports a typed 2.2.7 requirement; signed-out and
  network failures do not. Native 2.2.7 signed-out TUI-to-daemon publication was
  verified without a model prompt; authenticated nonempty Console quotas remain unproven.

## Publication requirements

Launch authentication supplies provenance; a caller must not choose another
launch, pane or harness. Sequence reports within a launch independently of native
conversation binding. Unknown account identity remains source-qualified and must
not merge unrelated accounts, except the explicit product fallback that assumes
unattributed Omp OpenCode Go reports are one account across launches (newest
sample wins; distinct keys in one Omp profile merge; other providers and
accounts are unaffected). Keep backend receipt time separate from native
observation time; retaining an old value is not a fresh observation. Preserve
all independently reported windows and unknown fields. Neither a reset time
passing nor a missing window establishes zero use or renewed availability.

The latest user decision keeps collection and display broad for this iteration:
use supported native provider/account-pool APIs as-is, without speculative
exact-account filtering. The daemon presents the same ordered Summary to the
terminal and mobile clients. Matching display values can fold without implying
account equality. Details exposes the latest accepted report from each live launch,
not its history. A connection failure does not refresh cached observations. Focus only
changes terminal emphasis, not which observations appear or their order.

The user rejected all statusline/footer modification routes for Claude and
Antigravity, including preserving wrappers. Do not configure a custom statusline,
hide native output, edit profiles during ordinary execution, or parse rendered
status text. Unsupported surfaces remain unavailable with a concrete reason.

## Implemented collector slice

Codex observes existing private native traffic on a bounded off-forwarding worker.
It preserves all native limit buckets, sparse updates, native duration/reset
values, spend caps and credit balances. Account changes and reconnects invalidate
correlation; provider-specific reads retain their selected-thread provenance.
Sequence numbers belong to the supervisor, not transient proxy connections.

Omp and Pi share a response-header projector and bounded latest-report publisher.
Missing account identity remains unknown. Selection changes preserve prior native
observations and their timestamps. Usage is launch-scoped, independent of
conversation/MCP admission. Shutdown/reload cancels helpers; failed or ambiguous
publication is not replayed. Managed and explicitly installed bundles use the
same asset lists and publisher.

`capture usage --stdin` validates a bounded full report and requires positive
backend acceptance through the existing launch-authenticated capture transport.
Usage publication does not require conversation binding or confer semantic
status. Launch retirement withdraws the report; one-shot helper EOF doesn't.
The helper also accepts `--harness HARNESS --capture-file PATH` after `--stdin`.
`capture usage-context` accepts the same private-file arguments and returns only
launch ID, pane ID and harness as plain JSON. For Claude it can also return an
opaque key derived from the canonical config directory, without sending the
path or reading the profile's contents. Both helpers reuse the native private-file
loader; native mods never need to parse or expose capture capabilities.


### Dependency decision

Reuse the existing native proxy, capture transport, Serde and native extension
events. Omp's maintained header normalizers establish the field contracts, but
importing its package into independent Pi would introduce a runtime harness
dependency. The shared portable field projector is narrow glue, not a provider
SDK: it copies only documented quota fields and makes no network/auth calls.
No new dependency was needed for this slice.

### Verification

Incremental debug Rust 1.96.1, Linux 7.3.5 x86-64, private native Unix/WebSocket
fixtures and offline callback executable; no real providers or live sessions.

- `cargo test --locked -p bkpr --bin bkpr harness::codex`: 43 passed, one
  intentionally ignored subprocess fixture. Includes byte-preserving native
  requests and pre-binding usage publication.
- `cargo test --locked -p bkpr --bin bkpr harness::install::pi`: one passed.
- `cargo clippy --locked -p bkpr --all-targets -- -D warnings`: passed after the
  final Rust edit; touched-file `rustfmt --check` passed.
- Separate `bun test` processes for `integration/shared/usage.test.ts`,
  `integration/pi/index.test.ts`, `integration/pi/activation.test.ts` and
  `integration/omp/index.test.ts`: 38 passed. The Omp file was rerun after replacing
  its unsupported model-selection event with supported native callbacks.
- Actual `Observer::response` micro-workload: 32 warmup and 512 samples of
  8,665-byte irrelevant native output messages, optimization level 1 with debug
  assertions. p50 4,303 ns, p95 4,593 ns, p99 4,797 ns, max 7,866 ns.
  Raw evidence: `target/smoke/usage-observer/results.log`. This measures observer
  overhead, not terminal input-to-presentation latency.
