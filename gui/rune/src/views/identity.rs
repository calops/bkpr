//! The glass identity shown beside navigation controls.

use super::pane::breadcrumb;
use crate::fonts::block_line;
use crate::theme::{self, Palette};
use crate::ui::{Blur, GlassLayer, announced, glass, mono, sans, server_name};
use rune::{El, TextStyle, col, row, text};

/// The connection or creation status of a catalog, not a navigation action.
pub(super) enum CatalogStatus<'a> {
    /// A retained list without a live connection.
    Offline(&'a str),
    /// A brief status of a creation requested from the current visit.
    Creation(&'a str),
}

impl CatalogStatus<'_> {
    fn font(scale: f32) -> TextStyle {
        sans(12.0 * scale, 600.0)
    }

    /// The announced status label, independent of the surface behind it.
    pub(super) fn label(self, scale: f32, p: &Palette) -> El {
        let (key, caption, ink) = match self {
            Self::Offline(caption) => ("offline-status", caption, p.error),
            Self::Creation(caption) => ("creation-status", caption, p.secondary),
        };
        announced(
            text(caption.to_owned())
                .key(key)
                .role("status")
                .label(caption.to_owned())
                .font(Self::font(scale))
                .color(ink)
                .min_w(0.0)
                .truncate(),
        )
    }
}

/// The identity shown by a catalog, with a connection glyph only for a named session.
pub(super) enum CatalogIdentity<'a> {
    /// An aggregate page with no single session.
    Title(&'a str),
    /// A named session on its own host.
    Session {
        /// The session's name.
        name: &'a str,
        /// The host name, when known.
        host: Option<String>,
    },
}

/// A non-interactive glass identity with a hit barrier above the scrolling content.
pub(super) struct IdentityPill {
    /// Height of the pill's face and blur plate.
    pub(super) height: f32,
    content: El,
}

impl IdentityPill {
    /// Chat's real session and workspace breadcrumb.
    pub(super) fn workspace(session: &str, workspace: &str, offline: bool, p: &Palette) -> Self {
        Self {
            height: theme::BACK_SIZE,
            content: breadcrumb(session, workspace, None, offline, p),
        }
    }

    /// A catalog title with status beside it, or a session with its host and status below.
    pub(super) fn catalog(
        identity: CatalogIdentity<'_>,
        status: Option<CatalogStatus<'_>>,
        scale: f32,
        p: &Palette,
    ) -> Self {
        let offline = matches!(status, Some(CatalogStatus::Offline(_)));
        let name_font = mono(15.0, 700.0);
        let context_height = block_line(&CatalogStatus::font(scale)).max(15.0);
        let height = theme::BACK_SIZE.max(block_line(&name_font) + context_height + 3.0);
        let title = |name: &str| {
            text(name.to_owned())
                .key("title")
                .font(name_font)
                .color(p.ink)
                .min_w(0.0)
                .truncate()
        };
        let (heading, host) = match identity {
            CatalogIdentity::Title(name) => (title(name), None),
            CatalogIdentity::Session { name, host } => (server_name(title(name), offline, p), host),
        };
        let host = host.map(|host| {
            text(host)
                .key("catalog-host")
                .font(mono(11.0, 650.0))
                .color(p.secondary)
                .max_w_frac(0.44)
                .min_w(0.0)
                .truncate()
        });
        let status = status.map(|status| status.label(scale, p));
        let content = if let Some(host) = host {
            col().child(heading).child(
                row()
                    .key("identity-context")
                    .h(context_height)
                    .center_y()
                    .gap(8.0)
                    .child(host)
                    .children(status),
            )
        } else {
            row()
                .center_y()
                .flex_wrap()
                .gap(3.0)
                .child(heading)
                .children(status)
        };
        Self {
            height,
            content: content.grow(1.0).min_w(0.0),
        }
    }

    /// Place the blur plate and its face together; `visible` also gates their hit state.
    pub(super) fn place(
        self,
        layer: &mut GlassLayer<'_>,
        [left, top, right]: [f32; 3],
        visible: impl Fn(El) -> El,
        p: &Palette,
    ) {
        layer.surface(
            "breadcrumb",
            self.height / 2.0,
            |element| {
                visible(
                    element
                        .h(self.height)
                        .pin(Some(left), Some(top), Some(right), None),
                )
            },
            glass(self.height, p, Blur::Plate)
                .pl(13.0)
                .pr(16.0)
                .center_y()
                .child(self.content),
        );
    }
}
