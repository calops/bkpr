# Backend-owned notifications

## Status and prerequisite

The backend event/store/subscription foundation, best-effort TUI desktop presentation and host-owned UnifiedPush enrollment/delivery are implemented. Backend push acceptance uses isolated TLS providers and an independent receiver; Android distributor registration and phone display are not implemented acceptance. The lifecycle prerequisite is one long-lived `bkprd` per host/OS user, owning multiple independent sessions. Closing the last workspace closes that session and its attached clients, not the daemon. An empty daemon remains idle and available. Notification handling lives inside `bkprd`, not an additional local daemon. Desktop presentation is tracked in [issue #7](https://github.com/calops/bkpr/issues/7); the future publisher-operated push relay is a separate remote deployment.

Named sessions retain independently leased endpoints and recovery roots inside the host process. Incompatible live daemons are never adopted, replaced or stopped automatically. Explicit private runtime/state roots remain available for isolated fixtures.

## Implemented foundation

Authenticated OSC 7501 observations are captured through the existing canonical
engine status reducer before PTY-read/frame coalescing. Native status enrollment,
binding and foreground process-birth checks retain their existing authority.
Per-pane ordering and feed epochs fence replacement; no status-only process scan
or second terminal parser is introduced.

Routine working reports, duplicate reports and disabled notification kinds do
not write durable notification records. Episode state remains tracked in the
volatile worker so policy changes never replay an episode that already
happened. Episode suppression is volatile and withdrawn with its source; a
restart never restores live authority from historical rows. Distinct attention
categories remain eligible within an episode. Only an explicit working-to-idle
transition produces per-agent idle; done requires an explicit report.

All notification eligibility goes through the host policy rules keyed by the
typed `NotificationKind` table:

| Backend source/event | Kind | Default |
| --- | --- | --- |
| Committed channel attention (agent notes, questions and reports that request user attention) | `attention` | enabled |
| Blocked agent attention (question, permission or auth category, or uncategorized) | `attention` | enabled |
| Explicit harness error | `error` | enabled |
| All observed live agents in a session become idle after activity | `all_idle` | enabled |
| Individual working-to-idle transition | `idle` | disabled |
| Explicit harness-reported done | `done` | disabled |

Channel attention shares the `attention` kind with blocked agent attention:
channel notes, questions and reports that request user attention notify by
default. Blocked attention delivers
every validated category, including `auth`, because each requests explicit user
action. Completion and per-agent idle are still derived and recorded in volatile
state; only their default notification eligibility is suppressed, and both can
be enabled later through policy rules.

The aggregate `all_idle` alert is session-wide across workspaces. Relevant live
agents are the session's currently tracked pane observations; withdrawal or
replacement removes a pane without fabricating idle. A session enters an
all-idle episode only on an explicit idle transition when every tracked pane is
idle and at least one agent reported `working` since the previous episode. It
notifies once per episode and re-arms only when a tracked agent reports
`working` again. Its structured source is the owning session without pane or
workspace identity, so host and session policy rules control it and workspace
or pane rules do not match it.

Storage schema version 2 migrates an existing version-1 host whose root policy
is exactly the previous implicit default vector (`attention`, `error`, `idle`,
`done`, in that order) to the new defaults above. Any customized or reordered
root policy and every scoped rule are preserved, and storage version 2 never
migrates an explicit later policy back. Version 1 recorded no policy provenance,
so an explicitly saved root rule identical in content and order to that implicit
default is indistinguishable and migrates as well. An explicit override that
includes the suppressed kinds remains available:

```sh
bkpr request --socket "$XDG_RUNTIME_DIR/bkpr/d" \
  '{"version":12,"op":"notifications","request":{"method":"policy_set","policy":{"scope":{},"kinds":["attention","error","all_idle","idle","done"]}}}'
```

More-specific saved rules still override the host rule. This changes event
eligibility, not the TUI's local focused-pane suppression.

One bounded worker owns the host's private `notifications/notifications.sqlite3`.
`rusqlite` 0.42.0 is MIT-licensed and actively maintained
([release metadata](https://crates.io/api/v1/crates/rusqlite/0.42.0)).
Defaults are disabled and bundled SQLite avoids a new system-library dependency
in copied Nix recipes. This adds a native C build, not an async runtime or a
custom database/WAL implementation. A single connection uses SQLite's rollback
journal and full synchronization; subscribers never retain database readers.

Retained notification bodies are limited to 4,096 records and 8 MiB, with
seven-day expiry and a concrete next-expiry deadline rather than periodic
polling. Other bounds are 4,096 volatile episodes, 64 policy rules, 512 queued
work items, 32 in-flight requests and 32 waiting subscribers. Pages contain at
most 64 records and 128 KiB of record bodies. Saturation is rejected/reported,
not a pane-count limit or a successful-looking durable receipt.

Admission is nonblocking and not crash-proof capture: overflow or a crash before
commit can lose an observation. Persisted loss counters and cursor
`loss_generation` make continuity gaps explicit and acknowledgeable. A new
subscription establishes a current baseline without replay; resuming an older
cursor reports loss/pruning, and the returned cursor permits normal waiting
again. Shutdown success means accepted work drained, not lossless historical
capture, provider delivery or user read. Storage failures and unknown drain
outcomes remain errors.

Unsafe paths and conflicting ownership fail closed. Ordinary corrupt/unavailable
notification storage leaves an explicit unhealthy notification service, without
disabling session execution or fabricating a cursor/policy. `Health` and host
`DaemonInfo` metadata expose this state; no automatic repair overwrites the
database. A stalled worker retains its exclusive storage lease after a bounded
shutdown timeout.

The native API and examples are in the
[reference](reference.md#notification-records-and-subscriptions).

## Responsibilities

- `bkpr-core`: authoritative event derivation, notification policy, scoped destinations, bounded durable outbox and independent delivery records.
- `bkpr-server`: host-level service configuration, worker lifetime, startup and explicit daemon shutdown.
- `bkpr-protocol`: typed notification identities, events, subscriptions, cursors, destination management and delivery diagnostics.
- `bkpr-client`: TUI subscription, local desktop presentation, focus/visibility hints and notification activation/navigation. No backend implementation dependency.
- Mobile app: UnifiedPush connector/enrollment, minimal native message reception/presentation and notification-tap navigation. Receiving push never starts SSH or fetches a terminal scene.
- `bkpr-tui-framework`: terminal-native notification capabilities, coordinated output and reply handling where used. No competing output loop.

Reuse these boundaries; do not create an agent-specific spawning or notification subsystem, generic event platform, second terminal emulator, empty crates or a new authentication framework.

## Authoritative events

Status comes only from currently authorized OSC 7501/native observations under the existing launch, binding-generation, process-birth and foreground checks. Titles, CWD, output patterns, process presence and agent receiver readiness are not semantic status.

Current status publication coalesces state and frontend waits expose latest snapshots. Relevant validated transitions must be captured before coalescing can erase attention episodes; do not implement notifications by diffing client snapshots. Repeated reports, status text/progress changes and unrelated registry revisions must not manufacture new attention requests. Source withdrawal, native outlet EOF, foreground loss, binding replacement and clears are not successful task completion.

The default policy table above is authoritative for all implemented event
eligibility. Execution exit remains a separate lifecycle fact, distinguishing
user-requested closure from unexpected exit. Working/progress updates coalesce
an existing presentation where supported instead of producing a notification
storm; idle and done keep their explicit evidence requirements.

CI completion, application bells and explicit OSC application notification requests are later event sources with separate provenance and opt-in policy. Arbitrary OSC 9/99/777 content must not become authenticated harness status.

Existing agent inbox wake `Notification` and `whoami.notification_ready` remain their current native receiver/delivery domain. User alerts never reuse agent inboxes, wake receipts or processed-message acknowledgements.

Channel policy selects which agent notes, questions and reports request user attention.
A note addressed to the user requests it whatever that policy says; the
[reference](reference.md) lists what counts as addressed.
For eligible posts, the channel transaction retains bounded pending work. The
host commits its policy decision before the session retires that work, recording
a notification and destination jobs only when their policies allow it.
An interrupted transfer retries the same message identity, independently of the
unread badge and agent wakes. Pending transfer expires seven days after the post.
The notification source identifies the original session, workspace, channel and
message. Chat-attention push payloads include bounded, sanitized display labels
(session, workspace, agent/author, channel) and, by default, the committed
message text through the backend content policy. Dedicated attachment contents,
bytes and attachment lists are never included; non-chat payloads never include
chat text. Committed message text and display labels can still contain sensitive
content authored by users or agents.
Native notification queries opt in with `include_channel_attention` for
channel attention and `include_session_aggregates` for session-wide aggregate
alerts. Requests omitting the new flag retain their previous channel/pane
selection and advance past session aggregate records; older pane-only requests
also omit `include_channel_attention`. `supports_channel_notes` changes only how
channel notes are labelled, never which records are returned.
Rich mobile payloads extend the notification field allowlist; older Android
receivers that enforce the original seven-field shape reject them. Install the
updated receiver before enabling expanded rich payloads from the backend.
Session-wide aggregate alerts carry session-only presentation without a
workspace fallback.

## Events, notifications and deliveries

Keep distinct records:

1. Event: source identity, observed time, kind and the relevant validated transition.
2. Notification: user-facing meaning, stable identity, grouping/attention-episode key, expiry and structured source references.
3. Delivery: destination-specific attempt, acceptance/error/unknown state, retry deadline and expiry.

Qualify source references by owning endpoint/session and the relevant pane/launch/binding generation. Historical notification records do not restore live harness status, bindings, tokens or authority. Never persist terminal contents. Notification history records persist structured source identities and semantic categories (including the source session name), but no added workspace, agent, channel or message presentation fields. Mobile push payloads add only bounded, sanitized display labels and, for channel attention when the backend content policy enables it (default included), the committed message text. Dedicated attachment metadata/contents, terminal contents, prompts, arbitrary status messages and backend credentials are never included; message text and labels themselves are not secret-scanned and can contain sensitive author-supplied content. The encrypted push plaintext remains bounded to 3,000 bytes with UTF-8-safe truncation and ellipsis; control and Unicode format characters are removed. The policy is a typed backend option (`NotificationContentPolicy`, default `include_channel_message_text: true`) intended to be driven by future configuration.

Coalesce repeated/superseded updates within an attention episode, not unrelated lifecycle or permission events. Define finite byte/retention budgets and observable overflow/gap handling; never silently claim lossless capture or exactly-once delivery. Initial subscription establishes a baseline; reconnect must not replay all old statuses as new alerts.

## Routing and presentation

Destinations select scope (host/session/workspace/pane), event filters, delivery preferences and an independently enabled/error state. Explicit fan-out first. Do not suppress configured phone push merely because a TUI is attached: attachment is not evidence of attention.

Each attached TUI independently presents best-effort desktop notifications from its live session subscriptions. Multiple TUIs may display the same event, including on the same desktop. There are no global desktop claims, durable presentation receipts, retries or physical-desktop deduplication requirements. This supersedes the earlier shared logical desktop grouping proposal; it does not relax backend record durability or future push delivery contracts.

TUI clients suppress an intrusive alert only for their own actually attended source, using observed physical focus and the current owner-qualified pane/launch/binding. Unknown focus is not known attention. A fresh subscription or reconnect establishes a baseline rather than replaying history. Disconnection, unsupported presentation capabilities, source retirement and bounded resource eviction may lose desktop alerts; no terminal write is an acceptance/display acknowledgement. Notification presentation is separate from pane input, sizing and clipboard authority.

Notification activation navigates to a structured source using ordinary client authority, never injects input, executes a provider-supplied command or implicitly creates/replays a pane. Mobile tap references carry only the connector instance, store, session and notification identities plus destination metadata (chat versus workspace, owning workspace and for chat the channel/message identity) that Rust validates against the authoritative host notification record before opening workspace chat on that channel and positioning the notified message, or the workspace view. Missing/retired sources are reported honestly. User read/dismiss actions and provider acceptance are distinct from application task completion.

Cross-device escalation or delayed phone fallback is not an initial routing requirement; it needs explicit deadlines and acknowledgement semantics.

## Durable outbox and responsiveness

The provider outbox/retry design below applies to daemon-owned push delivery. Best-effort TUI desktop attempts do not acquire durable claims or report delivery receipts.

The host daemon remains alive after zero sessions and owns delivery independently of any viewer or particular session. Capture compact immutable events and hand off after releasing pane/registry/capture locks. Do not run network, provider calls, storage work, process scans or full-scene cloning on status publication or frontend input/render paths.

Use bounded off-path work, destination isolation, cancellable requests and concrete deadline-based scheduling. Idle workers must sleep; no recurring polling, forced refresh or busy reconnect loops. Configuration secrets/outbox state are separate from recovery/layout records, with private ownership/modes and redacted diagnostics.

Once durably accepted, a notification survives session closure and can be retried while the host daemon is running. No successful-looking durable acknowledgement after storage failure. No claim of cross-store atomicity or crash-proof capture before durable acceptance without implementing that contract. Surface notification health/gaps separately from semantic status. Explicit daemon shutdown drains within a defined bound and retains unfinished/unknown work; restart must not infer that ambiguous requests were never accepted.

Delivery records distinguish queued, dispatching, provider-accepted, failed, unknown, expired and disabled/revoked. Provider acceptance is not display/read/action. Retry transient failures with bounded backoff and provider deadlines; preserve ambiguity and deduplicate by notification identity. Do not blindly replay actions or terminal mutations.

## First push provider: UnifiedPush

UnifiedPush is a protocol, not our hosted relay. The Android distributor holds the shared push connection; the Bkpr app registers with it and receives/renders messages. Backend POST support alone does not supply a phone notification UI.

Use standard Web Push: RFC 8030 delivery, RFC 8291 `aes128gcm` encryption, and RFC 8292 VAPID where supported/required. Registration carries the exact endpoint plus receiver public key/authentication material; retrieve the publisher VAPID public key as necessary. Connector libraries generate keys/decrypt automatically, so minimal session/status content can use encryption without manual user key management. Endpoint URLs are bearer capabilities, not public diagnostics.

The app transports registration/rotation/revocation to the backend through the authenticated client boundary. Validate enrollment with a push challenge. Prevent arbitrary HTTP/SSRF forwarding: checked endpoint destinations, no unchecked redirects/DNS rebinding, and narrow explicit allowances for private self-hosted providers. Do not globally forbid legitimate private hosting or silently allow arbitrary private targets.

POST ciphertext to the enrolled endpoint, not a fabricated ntfy topic. Honor TTL, urgency, provider acceptance/rejection and subscription expiry. A successful HTTP submission does not establish device delivery. Keep payloads well below provider limits and avoid any need to fetch terminal content to display a notification.

### Selected publisher (2026-11-17)

The user selected `web-push` 0.11.0 with its default HTTP clients disabled,
using the supported exact-origin VAPID claim override and a controlled Reqwest
transport. The user explicitly accepts its known `crypto-bigint` advisory
exposure while upstream remediation is pending. The risk is unresolved, not
silently waived by tests or described as fixed. The older spike recommendation
below is historical; it does not block the selected integration.

The adapter keeps HTTPS certificate validation, validates and pins resolved
addresses per attempt, disables ambient proxies/redirects/automatic retries,
and requires explicit CIDR exceptions for private providers. Expiry and failed
or ambiguous provider attempts remain separate from device delivery.

The transport reuses Reqwest/Rustls rather than an HTTP implementation of our
own. `iprfc` 1.0.0 (MIT OR Apache-2.0) supplies checked-in IANA special-purpose
address tables; its package has no build-time or runtime table fetch. The
[table provenance](https://github.com/al8n/iprfc/blob/ae8a78b6b33863b273359ec0ac79e9788a8f4f8d/data/iana/README.md)
records the 2025-10-09 snapshots. Private exceptions include narrowly selected
RFC 1918, ULA, loopback and CGNAT ranges, permitting self-hosted and Tailscale
providers. Link-local, multicast, unspecified and known cloud metadata
addresses remain denied even inside an exception.

All resolved addresses must pass policy before a request is pinned to them.
DNS admission is bounded across abandoned requests: at most four queued/running
blocking resolver calls, with each permit retained until the actual resolver
returns, not merely until its async waiter times out. HTTP has no automatic
retry; the durable scheduler decides whether a recorded outcome is safe to
retry. Any HTTP 2xx means provider acceptance, not phone delivery.

### Implemented host delivery contract

The [native management API](reference.md#push-destinations) owns a persistent
VAPID identity and proven subscriptions. Ten-minute encrypted nonce challenges
precede activation; the management receipt never reveals the nonce. Logical
destination IDs survive subscription rotation and renewal after provider expiry.
Monotonic generations fence stale proof, filter changes, revocation and late
network completions. Public device labels/settings survive bounded retirement;
subscription secrets do not. Empty filters mute automatic alerts without
destroying the proven route.

Eligible notification records and their outbox admissions commit in one SQLite
transaction, independent of terminal/session lifetime. Legacy `list` requests
receive only kinds their older readers can decode; aggregate-aware clients opt
into the complete destination-kind projection with `supports_all_idle`, while
new mobile builds surface `all_idle` as "All agents are idle". New enrollment
and filter changes never replay notification history. Enrollment/update/test receipts
promise exact-request deduplication for seven days and return its expiry; the
bounded ledger rejects saturation rather than dropping an unexpired promise.
Do not blindly retry an ambiguous mutation after its receipt horizon.

The outbox permits 512 pending jobs, at most 64 per destination, four independent
lazy network workers and six attempts. Event/test payloads expire after five
minutes, counted from the post for channel attention, and challenges after ten. A
channel post that reaches the host later is recorded in history without a push. There are at most 32 live logical destinations
and 32 pending generations. Recent terminal diagnostics and retired generations
are each bounded to 128. Overflow is durably counted, never disguised as delivery.
Shutdown/restart preserves queued work and records interrupted dispatch as
unknown rather than replaying a potentially accepted send. When the content
policy includes chat text, the compact bounded plaintext payload remains in the
private push outbox while queued or dispatching and is cleared on terminal
settlement (provider acceptance, rejection, expiry or unknown dispatch); private
SQLite page or journal retention is not a secure-erasure guarantee.

### Backend acceptance (2026-11-17)

`target/smoke/unifiedpush/actual-3/acceptance.json` records 15 passing checks with
an immutable incremental-dev `bkpr`/`bkprd` pair, UID 1000 and loopback-only
network isolation. Real OpenSSH carried enrollment and confirmation JSON through
stdin. Synthetic native managed executables emitted authenticated OSC 7501 over
real PTYs; no model service, user session, profile or approval cache was used.

The independent receiver verified encrypted challenges/status payloads, exact
VAPID identity/audience including port, ES256 signatures, TTL, tamper rejection
and wrong-auth rejection. Scenarios covered scope/muting/rotation, expired-route
renewal, 2xx acceptance, 404/410 expiry, 429/503 scheduling, redirect rejection,
ambiguous EOF without replay, last-session closure, restart, TLS/endpoint
rejection, writer-lock failure without a receipt/send, bounded admission and
secret-free management diagnostics. Both inner and namespace cleanup reported
no surviving owned processes.

With one TLS provider held mid-response, health/history completed in 1.93/3.07 ms
and another provider was accepted in 95.2 ms while the first remained
dispatching. These are informational loopback observations, not latency budgets.

| Isolated daemon state | CPU ticks over two seconds | Threads | RSS (KiB) |
| --- | ---: | ---: | ---: |
| Before enrollment | 0 | 3 | 16,824 |
| After delivery settlement | 0 | 7 | 24,604 |

The second sample followed restart and delivery work; this is not a controlled
memory-growth comparison. No real distributor, phone decryption, background
wake or OS notification display was tested. HTTP acceptance remains only
provider acceptance.

### Publisher feasibility spike (2026-11-16)

The isolated incremental-debug spike exercised genuine library encryption/signing
through Reqwest 0.12 with Rustls and a private, explicitly trusted TLS receiver.
The receiver independently checked ES256 signatures, the enrolled publisher key,
exact origin including port, expiry, TTL 60, urgency and decrypted session/status
bytes. No real distributor, phone, account or provider was contacted.

| Published candidate | License | Normal package closure, including candidate | Observed fit |
| --- | --- | ---: | --- |
| [`web-push` 0.11.0](https://docs.rs/web-push/0.11.0/web_push/) with default clients disabled | Apache-2.0 | 139 | Working encrypted POSTs and VAPID with supported exact-origin override; ECE still requires OpenSSL and request types use HTTP 0.2. |
| [`web-push-native` 0.5.0](https://docs.rs/web-push-native/0.5.0/web_push_native/) with only `vapid` | MIT OR Apache-2.0 | 123 | Transport-neutral HTTP 1 request, pure-Rust encryption; receiver decrypted correctly but rejected VAPID on the fixture's non-default port. |

Counts are unique normal-dependency packages in the locked combined spike, not
compile-time or memory measurements and not the selection criterion.

Both libraries' default VAPID audience construction drops a non-default port.
`web-push` exposes `add_claim("aud", exact_origin)`, which the spike used
successfully without custom signing. Native's emitted audience remained
`https://push.fixture` instead of the actual port-qualified origin; its signed
requests received HTTP 403. The source still has this gap at upstream revision
`e7a7787bc5300eed0876285b35e75b2e8d86f2ad`.
Native also couples TTL and JWT validity without enforcing VAPID's 24-hour
maximum; the long-TTL issue is source-derived, not a runtime result here.
The established library's actual plaintext bound is 3,052 bytes: that size
succeeded and 3,053 failed, despite documentation advertising 3,800.

**Security gate:** both resolved chains include `crypto-bigint` 0.5.5 through
`jwt-simple` 0.12.17 and the RustCrypto curve stack.
[RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387.html)
fixes secret-dependent timing issues in versions 0.7.6 and later. This proves
affected dependency exposure, not practical exploitability of these adapters.
Native's [unreleased changelog](https://github.com/leotaku/web-push-native/blob/e7a7787bc5300eed0876285b35e75b2e8d86f2ad/CHANGELOG.md)
includes the crypto upgrades and a malformed-auth deserialization panic fix.
The spike disabled native's unused subscription-serialization feature and
validated auth length; that does not resolve the cryptographic advisory.

**Recommendation:** prefer the transport-neutral native design, but do not ship
either evaluated release unchanged. Seek upstream security publication and
exact-origin/independent-expiry fixes, then repeat this acceptance on the exact
candidate revision. The established crate remains an alternative if its crypto
dependencies are modernized; its supported audience override is sufficient
for the demonstrated port issue. Do not maintain replacement encryption or JWT
signing code to work around these dependencies.

The receiver observed 20 encrypted POSTs. Established requests preserved 201,
400, 401, 403, 404, 410, 429 with `Retry-After: 120`, 503 and 302; redirects were
not followed. Deliberate EOF after receiving a POST stayed an unknown transport
outcome without another POST. Tampered ciphertext, a wrong subscription secret,
an unenrolled publisher and altered TTL were rejected. Five endpoint-policy
cases rejected plaintext HTTP, userinfo, an unapproved origin and disallowed
or mixed resolved-address sets. Valid requests used the exact pinned loopback
address with proxies disabled. This is explicit fixture allowlisting, not a
complete general-purpose public-IP/SSRF implementation or a real DNS-rebinding
attack test. Minimal payload encryption worked for both libraries.

Evidence: `target/smoke/webpush-spike/evidence/acceptance.json`,
`verification-summary.json`, `crypto-chain.txt` and the candidate dependency
trees/notes under that evidence root. Reproduction sources and lockfile are
archived in `target/smoke/webpush-spike/source.zip`; loose sources and ephemeral
fixture private keys are removed. No production manifest/lock, daemon, session
or product executable was changed. Enrollment, durable push delivery and mobile
UI acceptance are not implemented by this experiment.

### Protocol sources

- https://unifiedpush.org/developers/intro/
- https://unifiedpush.org/developers/spec/definitions/
- https://unifiedpush.org/developers/implementations/
- https://www.rfc-editor.org/rfc/rfc8030
- https://www.rfc-editor.org/rfc/rfc8291
- https://www.rfc-editor.org/rfc/rfc8292

## Desktop providers

The TUI uses the viewing terminal's positively queried [OSC 99 protocol](https://sw.kovidgoyal.net/kitty/desktop-notifications/), including when the TUI or its panes are SSH-hosted. No terminal-name guess enables it. The framework owns discovery, safe UTF-8/base64 framing, reply demultiplexing, physical focus and terminal-resource cleanup; the client owns source policy and navigation. One output owner handles all terminal traffic.

Desktop alerts show the event and `session · workspace · agent title`. The TUI looks up the workspace and sidebar title in the notification's owning session, never the foreground session. If that launch is no longer current, the alert uses the harness name rather than a replacement pane's title. If the workspace cannot be resolved, it says so. The TUI resolves these labels live from the owning session. Durable notification history remains body/label-free beyond its structured source identities, including the session name; mobile push payloads independently carry bounded, sanitized labels captured from the owning session, plus optional message text under the content policy above. Neither path adds attachment data, prompts, arbitrary status messages, terminal contents or transcripts as dedicated fields.

Each admitted session has one cancellable observer outside the management-worker pool, reusing a runtime and a one-page queue. Processing is round-robin and bounded to one page per UI turn. Empty pages advance the cursor without waking the UI unless health or continuity changes. New attachments and replacement stores establish a fresh baseline; observation failures stop that subscription without replay. Reconnecting the owning session starts a new baseline. At most 64 physical IDs/source callbacks are retained; expiry, eviction, attachment retirement and TUI exit release owned resources on a best-effort basis.

Only a positively observed, locally focused application pane with matching current source identity suppresses an alert. Logical session focus is not physical evidence. Click navigation requires confirmed activation reporting and closure support; otherwise the terminal may provide focus-only or non-actionable presentation according to its capabilities. Activation checks attachment generation, host/session runtime, pane ownership, process birth, launch and binding generation against current published metadata, then uses ordinary client navigation. Retired sources and blocking dialogs produce an honest local toast, not input injection, process creation or deferred automatic navigation.

Workspace channel notes, questions and reports arrive on the same notification
subscription as pane alerts. The typed source carries the owning session,
workspace, channel, message ID and sequence, not the body or attachments.
Clicking opens the original message. The TUI suppresses presentation only
when the exact source is rendered in the physically focused channel view.
The catalog supplies unread badges, not notifications. New attachments and
reconnects start a fresh feed baseline without replaying older alerts.

Session-wide aggregate idle alerts use the owning session as their source. The
OS alert title is `Bkpr · All agents are idle` and its body is the session name;
terminals that support only a title combine both into that title. They have no
pane or workspace navigation target, so activation closes the alert without
selecting or creating a pane. Pane alerts keep exact-source focus suppression;
aggregate alerts are not suppressed by a single focused pane.

Unconfirmed/unsupported OSC 99 means no OS presentation attempt; a UI toast is not an OS delivery receipt. OSC 99 has no provider-acceptance/display acknowledgement, so successful writes remain unknown outcomes. Multiple TUI instances may independently notify, and the OS may group or discard attempts. No direct native fallback or new dependency is installed: [notify-rust 4.19](https://docs.rs/notify-rust/4.19.0/notify_rust/) was evaluated, but a TUI-local native provider can target the wrong machine when the TUI itself is SSH-hosted. The selected terminal path preserves viewing-machine ownership.

Actual incremental-debug acceptance with Kitty 0.49.2, Dunst 1.13.2, private D-Bus/Xvfb and real loopback SSH is retained under `target/smoke/desktop-notifications/integrated-actual-4/`. It covers non-replaying fresh attachments, independent TUI attempts, physical popup activation to both local and remote sources, local focus suppression, retired-source rejection and device/input separation. `unconfirmed-actual-2/` proves real xterm leaves OSC 99 unconfirmed without emitting unsupported notifications or breaking ordinary pane input. Screenshots were inspected; owned cleanup had no survivors. Coordinated workspace tests (1,339 passed, 19 ignored), strict all-target Clippy, formatting and warnings-denied rustdoc passed for the joined source.

`target/smoke/desktop-context/actual-5/acceptance.json` records real Kitty/Dunst
alerts with the correct local and SSH owner labels while another session was
selected. The same Omp title appears in the recovery list and details while
live, after shell return, and after pane exit. The fixture made no model calls
or resume attempts; both cleanup survivor lists are empty. Cold-reopen and
explicit-title precedence also pass in the host-user registry regressions.

## Later provider: Bkpr publisher relay

Optional accounts explicitly link users' own daemons to a publisher-operated gateway. Daemons submit through outbound HTTPS with revocable pairing-scoped notification capabilities, not terminal credentials. The gateway alone holds the official apps' APNs/FCM provider authority; do not distribute those keys with the app or `bkprd`.

Initial content is bounded session/workspace/agent labels with the status or (for channel attention, configurable and enabled by default) the committed chat message text; dedicated attachments and backend credentials are excluded, while author-supplied text and labels are not secret-scanned. Pairing may exchange device encryption keys without manual key management. Relay accounts, deployment and official-store provisioning are not authorized by this design document.

## Delivery order and acceptance

1. Implemented: host daemon/session ownership, independent session closure, zero-session idle lifetime, creation/recovery, local/remote routing and explicit host shutdown. See [runtime acceptance](pane-first-mux/engine-proof.md#one-host-daemon-with-independent-local-and-remote-sessions).
2. Implemented: typed transitions, scoped policy, bounded durable notification records and observable health. Provider-specific delivery attempts remain part of their adapters.
3. Implemented: resumable scoped inspection/subscriptions with store identity, sequence and acknowledgeable loss generation.
4. Implemented: independent best-effort TUI desktop presentation and source activation through confirmed OSC 99, with local observed-focus suppression. See desktop provider acceptance above.
5. Implement UnifiedPush publisher and mobile enrollment/receiver. Exercise at least two distributors with isolated registrations and explicit test-device/provider approval.
6. Add the custom publisher relay later as another adapter, not a parallel notification model.

Verification must cover rapid/coalesced status changes, identity replacement/clear/EOF, duplicate reports, focused/unfocused clients, multiple TUI subscribers, disconnected destinations, expiry/revocation, failed durable commits, ambiguous provider outcomes, shutdown/restart and last-session closure. Use fake local providers for deterministic backend tests. A real UnifiedPush reference receiving app can prove publisher/distributor delivery before Bkpr mobile exists, but label that limit; it is not Bkpr app UI acceptance. Never operate on live user sessions, profiles, credentials, approvals or real model services as fixtures.
