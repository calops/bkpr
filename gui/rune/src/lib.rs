//! The Bkpr mobile client, drawn with Rune.
//!
//! The crate keeps Bkpr's backend, transport and authority contracts: all remote work goes
//! through `bkpr-foreground-transport`, and terminal content is projected from the canonical
//! backend scene. See `AGENTS.md` for boundaries and `README.md` for the dependency decision.

pub mod app;
pub mod appearance;
pub mod back;
#[cfg(test)]
mod blur_batch_tests;
pub mod chat;
#[cfg(test)]
mod chat_tests;
pub mod consent;
pub mod demo;
#[cfg(not(target_os = "android"))]
pub mod drive;
pub mod fixtures;
pub mod fonts;
pub mod glass_plan;
#[cfg(test)]
mod glass_plan_tests;
pub mod hosts;
pub mod icons;
pub mod identity;
pub mod markdown;
pub mod model;
pub mod motion;
pub mod notifications;
#[cfg(not(target_os = "android"))]
pub mod perf;
#[cfg(test)]
mod presentation_tests;
pub mod terminal;
pub mod theme;
pub mod ui;
pub mod views;
pub mod widgets;
pub mod worker;

#[cfg(target_os = "android")]
#[expect(unsafe_code, reason = "JNI entry points")]
mod android;
