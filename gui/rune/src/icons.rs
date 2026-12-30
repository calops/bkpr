//! The mobile icon set, embedded from `gui/rune/icons` and the client assets.
//!
//! The Codicons glyphs are CC BY 4.0 (Microsoft VS Code Codicons; each SVG keeps its source and
//! licence in `<metadata>`). The session server pair is Tabler Icons (MIT); the hive mark is
//! Material Design Icons (Apache-2.0). All draw in their element's colour.

use bkpr_protocol::HarnessKind;
use rune::{Color, El, Icon, icon};

macro_rules! icons {
    ($($name:ident => $path:literal),* $(,)?) => {
        $(
            #[doc = concat!("`", $path, "`.")]
            pub static $name: Icon = Icon::svg(stringify!($name), include_str!($path));
        )*
    };
}

icons! {
    ADD => "../icons/add.svg",
    ARROW_LEFT => "../icons/arrow-left.svg",
    CANCEL => "../icons/cancel.svg",
    CLAUDE => "../icons/claude.svg",
    COMMENT => "../icons/comment.svg",
    COPY => "../icons/copy.svg",
    DEVICES => "../icons/devices.svg",
    EDIT => "../icons/edit.svg",
    GIT_BRANCH => "../icons/git-branch.svg",
    KEY => "../icons/key.svg",
    LOCK => "../icons/lock.svg",
    OFFLINE => "../icons/offline.svg",
    OPENAI => "../icons/openai.svg",
    OPENCODE_DARK => "../icons/opencode-dark.svg",
    OPENCODE_LIGHT => "../icons/opencode-light.svg",
    PI => "../icons/pi.svg",
    RETRY => "../icons/retry.svg",
    SERVER => "../icons/server.svg",
    SETTINGS => "../icons/settings.svg",
    TABLER_SERVER => "../icons/tabler-server.svg",
    TABLER_SERVER_OFF => "../icons/tabler-server-off.svg",
    TERMINAL => "../icons/terminal.svg",
    TRASH => "../icons/trash.svg",
    WARNING => "../icons/warning.svg",
    HIVE => "../../../crates/bkpr-client/assets/hive.svg",
}

/// The Bkpr bee, also the mark of harnesses without one of their own.
pub static BEE: Icon = Icon::svg("BEE", include_str!(concat!(env!("OUT_DIR"), "/bee.svg")));

/// Start something.
pub static PLAY: Icon = Icon::svg(
    "PLAY",
    r#"<svg viewBox="0 0 24 24" xmlns="http://www.w3.org/2000/svg" fill="currentColor"><path d="M8 5.2 V18.8 A0.9 0.9 0 0 0 9.4 19.55 L19.6 12.75 A0.9 0.9 0 0 0 19.6 11.25 L9.4 4.45 A0.9 0.9 0 0 0 8 5.2 Z"/></svg>"#,
);

/// End something that runs.
pub static STOP: Icon = Icon::svg(
    "STOP",
    r#"<svg viewBox="0 0 24 24" xmlns="http://www.w3.org/2000/svg" fill="currentColor"><rect x="5.5" y="5.5" width="13" height="13" rx="2.2"/></svg>"#,
);

/// Stroked paths (attachment glyphs, a widget's mark, the composer's send arrow and the chat disclosure chevron),
/// with stroke widths in units of the 24-unit view box.
macro_rules! stroked {
    ($($name:ident: $doc:literal, $width:literal => $path:literal),* $(,)?) => {
        $(
            #[doc = $doc]
            pub static $name: Icon = Icon::svg(
                stringify!($name),
                concat!(
                    r#"<svg viewBox="0 0 24 24" xmlns="http://www.w3.org/2000/svg" fill="none" stroke="currentColor" stroke-width=""#,
                    $width,
                    r#"" stroke-linecap="round" stroke-linejoin="round"><path d=""#,
                    $path,
                    r#""/></svg>"#
                ),
            );
        )*
    };
}

stroked! {
    PAPERCLIP: "Attachment paperclip.", "3" => "M21.44 11.05 L12.25 20.24 A6 6 0 0 1 3.76 11.76 L12.95 2.57 A4 4 0 0 1 18.61 8.23 L9.41 17.43 A2 2 0 0 1 6.59 14.59 L14.41 6.78",
    SEND: "Composer send arrow.", "3" => "M12 20 V4 M5 11 L12 4 L19 11",
    CHEVRON_DOWN: "Disclosure chevron.", "4" => "M6 9 L12 15 L18 9",
    WIDGET: "Chat widget.", "2" => "M6.5 4 H17.5 A3.5 3.5 0 0 1 21 7.5 V16.5 A3.5 3.5 0 0 1 17.5 20 H6.5 A3.5 3.5 0 0 1 3 16.5 V7.5 A3.5 3.5 0 0 1 6.5 4 Z M7.5 15.5 V12.5 M12 15.5 V8.5 M16.5 15.5 V10.5",
    MAXIMIZE: "Fill the screen.", "2.4" => "M4 9 V6 A2 2 0 0 1 6 4 H9 M15 4 H18 A2 2 0 0 1 20 6 V9 M20 15 V18 A2 2 0 0 1 18 20 H15 M9 20 H6 A2 2 0 0 1 4 18 V15",
    CLOSE: "Dismiss cross.", "2" => "M6 6 L18 18 M18 6 L6 18",
    PEOPLE: "The members of a channel.", "2" => "M16 20 V18.5 A3.5 3.5 0 0 0 12.5 15 H5.5 A3.5 3.5 0 0 0 2 18.5 V20 M9 11 A3.5 3.5 0 1 0 9 4 A3.5 3.5 0 1 0 9 11 M22 20 V18.5 A3.5 3.5 0 0 0 19.4 15.1 M16 4.1 A3.5 3.5 0 0 1 16 10.9",
    HASH: "The channels of a workspace.", "2.2" => "M10 3 L7 21 M17 3 L14 21 M4 9 H21 M3 15 H20",
    CHECK: "The current choice of a list.", "2.4" => "M5 12.5 L10 17.5 L19 7",
    PERSON: "An authenticated human author.", "1.9" => "M12 11 A3.5 3.5 0 1 0 12 4 A3.5 3.5 0 1 0 12 11 M5 20 V19 A4.5 4.5 0 0 1 9.5 14.5 H14.5 A4.5 4.5 0 0 1 19 19 V20",
}

/// The bundled mark for a known harness, including the Bkpr fallback for unbranded harnesses.
pub fn harness(kind: HarnessKind, size: f32, tint: Color, dark: bool) -> El {
    let glyph = match kind {
        HarnessKind::Claude => &CLAUDE,
        HarnessKind::Codex => &OPENAI,
        HarnessKind::Omp | HarnessKind::Pi => &PI,
        HarnessKind::Opencode => return opencode(size, dark),
        HarnessKind::Agy
        | HarnessKind::Cursor
        | HarnessKind::Copilot
        | HarnessKind::Aider
        | HarnessKind::Cline
        | HarnessKind::Goose => &BEE,
    };
    icon(glyph, size).color(tint)
}

/// The OpenCode logo in its own colours at `size` points; its trademark guidelines forbid tints.
pub fn opencode(size: f32, dark: bool) -> El {
    let (logo, ink) = if dark {
        (&OPENCODE_DARK, 0xEEEEEE)
    } else {
        (&OPENCODE_LIGHT, 0x1F1F1F)
    };
    rune::icon(logo, size).color(rune::Color::srgb(ink))
}
