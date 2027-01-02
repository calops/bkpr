//! Presentation rules of the mobile app.
//!
//! The crate turns backend facts and stored preferences into plain rows, blocks and values. It
//! has no UI toolkit or platform dependency; the app maps the results onto its own models and
//! components.

#[cfg(feature = "storage")]
pub mod appearance;
#[cfg(feature = "history")]
pub mod chat_draft;
#[cfg(feature = "history")]
pub mod chat_history;
#[cfg(feature = "history")]
pub mod chat_images;
pub mod chat_markdown;
#[cfg(feature = "history")]
pub mod chat_questions;
#[cfg(feature = "history")]
pub mod chat_reader;
#[cfg(feature = "history")]
pub mod chat_widgets;
pub mod links;
#[cfg(feature = "platform")]
pub mod platform;
#[cfg(feature = "push")]
pub mod push;
pub mod terminal_images;
pub mod usage;
