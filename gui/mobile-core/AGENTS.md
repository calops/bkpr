# bkpr-mobile-core

Policy and presentation rules of the mobile app that do not depend on its UI toolkit. No UI toolkit, no JNI, no window or event loop. Decisions, wording, limits and stored formats belong here; how they look belongs to `gui/rune`.

## Layout

| Module | Feature | Owns |
| --- | --- | --- |
| `chat_markdown`, `links`, `usage` | none | Markdown to blocks, external link validation, usage rows |
| `terminal_images` | none | Which Kitty image generations to keep, scene validation, draw order |
| `chat_draft`, `chat_history`, `chat_images`, `chat_reader`, `chat_widgets` | `history` | Drafts and uploads, message windows, image loading, notification targets, which widgets run |
| `appearance` | `storage` | The stored glass preference |
| `platform` | `platform` | Clipboard and export contracts of the host platform, and their wording |
| `push` | `push` | UnifiedPush pairing, revocation and tap verification |

The default modules must not need a file system, Tokio or the transport.

## Invariants

- `push::Notifications` runs one pairing job at a time. Explicit notification activations have a separate, read-only verification job. Both call the blocking platform connector off the UI thread.
- An activation is only navigated to after its host, session and destination were verified over SSH. The front end fences completion by the activation and current profile.
- `chat_markdown` hides HTML comments by skipping the parser's events, never by cutting them out of Markdown source: that could make a link or a list of the text around them. Only text shown literally has them cut out. A caption or mention inside a comment shows nowhere but keeps its key reserved.
- `ExportTransfer` reports its end unless the platform took the file over with `hand_off`.
- `terminal_images::Textures::validate` runs before a scene is applied, so a refused scene leaves the shown one intact.
- `Store::finish` only bounds its own store. The app keeps the stores of several chats, so it calls `chat_images::make_room` over all of them first.
- `chat_widgets` starts nothing by itself: only the reader's press of Run does, and only with `Support::Ready`. It has no process or thread. Whatever drops a run cancels the read of its script.
- Drafts are never resubmitted after an uncertain delivery.

## Checks

`cargo test -p bkpr-mobile-core --all-features` from `gui/`, and the tests in `gui/rune`. `gui/check.sh` runs both.

`gui/Cargo.lock` serves only the tests of the shared crates; the app ships what `gui/rune/Cargo.lock` names. Keep the first a subset of the second, so that the tests run the shipped versions: copy the app's lock over it, then run `cargo metadata --offline --manifest-path gui/Cargo.toml`, which removes what the crates don't use.
