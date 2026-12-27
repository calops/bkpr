//! Presentation rules shared by the Slint and Rune mobile front ends.
//!
//! The crate turns backend facts and stored preferences into plain rows, blocks and values. It
//! has no UI toolkit or platform dependency; each front end maps the results onto its
//! own models and components.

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
pub mod chat_reader;
pub mod links;
#[cfg(feature = "platform")]
pub mod platform;
#[cfg(feature = "push")]
pub mod push;
pub mod terminal_images;
pub mod usage;
