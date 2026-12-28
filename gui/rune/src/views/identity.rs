//! The glass identity shown beside navigation controls.

use super::pane::breadcrumb;
use crate::fonts::block_line;
use crate::icons;
use crate::theme::{self, Palette};
use crate::ui::{Blur, GlassLayer, announced, glass, mono, sans};
use rune::{El, col, icon, row, text};

/// The connection or creation status of a catalog, not a navigation action.
pub(super) enum CatalogStatus<'a> {
    /// A retained list without a live connection.
    Offline(&'a str),
    /// A brief status of a creation requested from the current visit.
    Creation(&'a str),
}

/// A non-interactive glass identity with a hit barrier above the scrolling content.
pub(super) struct IdentityPill {
    /// Height of the pill's face and blur plate.
    pub(super) height: f32,
    content: El,
}

impl IdentityPill {
    /// Chat's real session and workspace breadcrumb.
    pub(super) fn workspace(session: &str, workspace: &str, p: &Palette) -> Self {
        Self {
            height: theme::BACK_SIZE,
            content: breadcrumb(session, workspace, None, p),
        }
    }

    /// The catalog's title and, for one session, its actual host. The status has its own line
    /// beside the host, so the connection can change without moving the title or the list.
    pub(super) fn catalog(
        name: &str,
        host: Option<String>,
        status: Option<CatalogStatus<'_>>,
        scale: f32,
        p: &Palette,
    ) -> Self {
        let offline = matches!(status, Some(CatalogStatus::Offline(_)));
        let name_font = mono(15.0, 700.0);
        let status_font = sans(12.0 * scale, 600.0);
        let context_height = block_line(&status_font).max(15.0);
        let height = theme::BACK_SIZE.max(block_line(&name_font) + context_height + 3.0);
        let (glyph, color) = if offline {
            (&icons::OFFLINE, p.error)
        } else {
            (&icons::SERVER, p.muted)
        };
        let heading = row()
            .center_y()
            .gap(6.0)
            .child(icon(glyph, 14.0).color(color).a11y_hidden())
            .child(
                text(name.to_owned())
                    .key("title")
                    .font(name_font)
                    .color(p.ink)
                    .min_w(0.0)
                    .truncate(),
            );
        let host = host.map(|host| {
            text(host)
                .key("catalog-host")
                .font(mono(11.0, 650.0))
                .color(p.secondary)
                .max_w_frac(0.44)
                .min_w(0.0)
                .truncate()
        });
        let status = status.map(|status| {
            let (key, caption, ink) = match status {
                CatalogStatus::Offline(caption) => ("offline-status", caption, p.error),
                CatalogStatus::Creation(caption) => ("creation-status", caption, p.secondary),
            };
            announced(
                text(caption.to_owned())
                    .key(key)
                    .role("status")
                    .label(caption.to_owned())
                    .font(status_font)
                    .color(ink)
                    .min_w(0.0)
                    .truncate(),
            )
        });
        Self {
            height,
            content: col().grow(1.0).min_w(0.0).child(heading).child(
                row()
                    .key("identity-context")
                    .h(context_height)
                    .center_y()
                    .gap(8.0)
                    .children(host)
                    .children(status),
            ),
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
