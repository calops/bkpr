//! The mobile icon set, embedded from `gui/rune/icons` and the client assets.
//!
//! The Codicons glyphs are CC BY 4.0 (Microsoft VS Code Codicons; each SVG keeps its source and
//! licence in `<metadata>`); the hive mark is Material Design Icons (Apache-2.0), as recorded with
//! `crates/bkpr-client/assets`. All draw in their element's colour.

use rune::Icon;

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
    TERMINAL => "../icons/terminal.svg",
    TRASH => "../icons/trash.svg",
    WARNING => "../icons/warning.svg",
    HIVE => "../../../crates/bkpr-client/assets/hive.svg",
}

/// The Bkpr bee, also the mark of harnesses without one of their own.
pub static BEE: Icon = Icon::svg("BEE", include_str!(concat!(env!("OUT_DIR"), "/bee.svg")));

/// Stroked paths (attachment glyphs, the composer's send arrow and the chat disclosure chevron),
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
    CLOSE: "Dismiss cross.", "2" => "M6 6 L18 18 M18 6 L6 18",
}

/// The OpenCode logo in its own colours at `size` points; its trademark guidelines forbid tints.
pub fn opencode(size: f32, dark: bool) -> rune::El {
    let (logo, ink) = if dark {
        (&OPENCODE_DARK, 0xEEEEEE)
    } else {
        (&OPENCODE_LIGHT, 0x1F1F1F)
    };
    rune::icon(logo, size).color(rune::Color::srgb(ink))
}
