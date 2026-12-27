# bkpr-mobile-core

Policy and presentation rules shared by the Slint and Rune mobile front ends. No UI toolkit, no JNI, no window or event loop. If both apps need the same decision, wording, limit or stored format, it belongs here; how it looks belongs to each front end.

## Layout

| Module | Feature | Owns |
| --- | --- | --- |
| `chat_markdown`, `links`, `usage` | none | Markdown to blocks, external link validation, usage rows |
| `terminal_images` | none | Which Kitty image generations to keep, scene validation, draw order |
| `chat_draft`, `chat_history`, `chat_images`, `chat_reader` | `history` | Drafts and uploads, message windows, image loading, notification targets |
| `appearance` | `storage` | The stored glass preference |
| `platform` | `platform` | Clipboard and export contracts of the host platform, and their wording |
| `push` | `push` | UnifiedPush pairing, revocation and tap verification |

The wasm preview builds the crate without features, so the default modules must not need a file system, Tokio or the transport.

## Invariants

- `push::Notifications` runs one job at a time. Jobs block on the platform connector; a front end gives each its own thread and drops a job to withdraw it. A completion of a withdrawn job is ignored.
- A tapped alert is only navigated to after its host, session and destination were verified over SSH.
- `ExportTransfer` reports its end unless the platform took the file over with `hand_off`.
- `terminal_images::Textures::validate` runs before a scene is applied, so a refused scene leaves the shown one intact.
- `Store::finish` only bounds its own store. Rune keeps the stores of several chats, so it calls `chat_images::make_room` over all of them first; Slint applies the same rule in its own `ensure_image_room`.
- Drafts are never resubmitted after an uncertain delivery.

## Checks

`cargo test -p bkpr-mobile-core --all-features` in `nix develop .#mobile`, from `gui/`. Changes here affect both apps: also run the `bkpr-foreground-runtime` and `bkpr-mobile-preview` tests and the tests in `gui/rune`.
