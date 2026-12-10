# Passive harness usage sources

Research for [#210](https://github.com/calops/bkpr/issues/210). Native limits are
provider/account facts, not token-cost estimates or semantic harness status.
Collectors must observe existing native traffic without issuing model or provider
requests, reading credentials, parsing PTYs, or inventing missing windows.

## Supported native surfaces

| Harness | Passive source | Reported limits | Missing facts and constraints |
|---|---|---|---|
| Codex | Existing private app-server TUI proxy | `account/rateLimits/updated`; responses to the TUI's own `account/rateLimits/read`, including `rateLimitsByLimitId`, primary/secondary windows, spend limits and credits | Notifications are sparse and lack account identity. Correlate native reads per connection. Never issue an extra read: it performs provider HTTP requests. |
| Omp | `after_provider_response` extension event | Native response headers; maintained pure Claude/Codex header normalizers | Headers do not identify the credential/account. Keep account identity unknown. `AuthStorage.usage.reports()` fetches from providers and is not a passive cache read. |
| Pi | `after_provider_response` extension event | Native response headers, including error/retry responses where supported | No account identity in this event. Coverage depends on provider/transport. Current native API also exposes `provider_stream_event`; session token totals are not allowances. |
| Claude | Native `statusLine.command` stdin | Independently optional five-hour, seven-day and gateway spend windows with reset instants | No account identity or complete model-specific quota map. Single user-owned command slot; existing command and native interface must remain intact. Existing command hooks do not carry quota windows. |
| Antigravity | Native `statusLine.command` stdin | Arbitrary quota bucket IDs, remaining fraction/count, reset instant, email and optional plan | No stable account subject, explicit duration, capacity or model-to-bucket mapping. Pinned 1.5.6 predates the 1.5.28 fix for fabricated missing counts as zero. Single command slot; private settings merge semantics need verification. |
| OpenCode 2 | Native plugin model/AI-SDK hooks | Native model/provider association; no proven passive full allowance subscription | `experimental.usage.limits` actively reads Console budgets and Go allowances. Calling it from a collector would violate passive-only collection. |

## Source ledger

- Codex inspected revision
  [`d87c8990222a2310c8bd40ab4b0af1976b561331`](https://github.com/openai/codex/tree/d87c8990222a2310c8bd40ab4b0af1976b561331):
  `codex-rs/app-server-protocol/src/protocol/v2/account.rs`,
  `app-server/src/request_processors/account_processor.rs`,
  `backend-client/src/client/rate_limit_resets.rs`, and
  `tui/src/app/{background_requests,account_status,app_server_events}.rs`.
  Preserve native bucket identity and duration; primary does not imply five hours.
  `account/updated` invalidates account association but does not identify the new
  account. Observe the TUI's subsequent `account/read`; never inspect login data.
- Omp inspected revision
  [`0a7b644cc724bbedf7273f5e36fa2a56642b037b`](https://github.com/can1357/oh-my-pi/tree/0a7b644cc724bbedf7273f5e36fa2a56642b037b):
  `packages/coding-agent/src/extensibility/extensions/types.ts`,
  `packages/ai/src/{types,usage,auth/usage}.ts`, and
  `packages/ai/src/usage/{claude,openai-codex}.ts`.
  The pure `parseClaudeRateLimitHeaders` and `parseCodexRateLimitHeaders` exports
  normalize existing headers without fetching. Provider modules also contain
  active fetch APIs; those must not be called by passive collectors.
- Pi maintained source:
  [extension types](https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/src/core/extensions/types.ts).
  `AfterProviderResponseEvent` contains only `status` and `headers`;
  `ModelSelectEvent` reports the selected native model.
- Claude first-party [statusline](https://code.claude.com/docs/en/statusline) and
  [hooks](https://code.claude.com/docs/en/hooks) references; published
  [`@anthropic-ai/claude-agent-sdk@0.3.337`](https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.337/sdk.d.ts).
  SDK rate-limit events are not command hooks or an attachable stream for an
  existing interactive process. Statusline callbacks run locally and consume no
  model tokens. A new native update can cancel an in-flight command.
- Antigravity first-party
  [statusline](https://antigravity.google/docs/cli/statusline/),
  [settings schema](https://antigravity.google/schemas/v1/settings.json), and
  [changelog revision `65aa749fb1cb7ac54563d2318a90a5db063c3770`](https://github.com/google-antigravity/antigravity-cli/blob/65aa749fb1cb7ac54563d2318a90a5db063c3770/CHANGELOG.md).
  Version 1.5.28 fixes unknown counts, 1.5.23 fixes superseded callback ordering,
  and 1.5.16 improves native long-turn refresh. The implementation is proprietary;
  public docs do not establish all pinned-version callback semantics.
- OpenCode inspected revision
  [`60350127951e223fb40a171d79637b4993468de2`](https://github.com/anomalyco/opencode/tree/60350127951e223fb40a171d79637b4993468de2):
  `packages/{schema,core}/src/usage-limits.ts`,
  `packages/protocol/src/groups/usage.ts`, and
  `packages/plugin/src/promise/{plugin,aisdk,event}.ts`.
  Console Go exposes rolling/weekly/monthly meters; budgets expose monetary
  caps, scopes and model sets. The local endpoint's implementation fetches both
  vendor endpoints, so its existence is not permission to poll it.

## Publication requirements

Launch authentication supplies provenance; a caller must not choose another
launch, pane or harness. Sequence reports within a launch independently of native
conversation binding. Unknown account identity remains source-qualified and must
not merge unrelated accounts. Keep backend receipt time separate from native
observation time; retaining an old value is not a fresh observation. Preserve
all independently reported windows and unknown fields. Neither a reset time
passing nor a missing window establishes zero use or renewed availability.

Statusline integration needs a preserving native configuration path. It must not
replace a user's command, enable a disabled callback, hide native output, edit
profiles during ordinary execution, or parse rendered status text. Any unsupported
surface remains unavailable with a concrete reason, not a successful empty or
fabricated observation.
