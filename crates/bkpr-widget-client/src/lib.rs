//! Runs posted PsychoScript widgets for a client, whatever it draws with.
//!
//! A `Worker` starts the sandboxed widget programs, asks them for each frame and hands what
//! changed to the client's `Encoder`. A widget out of sight gets no requests and uses no CPU.
//! `probe` says whether this computer can run them. Offering Run, fetching the script and
//! placing the picture stay with the client.

mod area;
#[cfg(feature = "testing")]
pub mod matched;
mod posted;
mod process;
mod programs;
mod worker;

pub use area::{Area, MAX_SIDE, SCALES, Surface};
pub use posted::{MAX_SOURCE_BYTES, WIDGET_MIME, is_widget, runnable, source};
pub use process::{Launched, Launcher, Program, trusted};
pub use programs::{Programs, Support, probe};
#[cfg(feature = "testing")]
pub use worker::testing::State;
pub use worker::{
    Encoded, Encoder, Input, InputTarget, Limits, OUTSIDE, PixelBudget, Presentation, Script,
    Update, Worker, encode_colors,
};

#[cfg(test)]
// The theme colors in it are the client's business.
#[allow(dead_code)]
#[path = "../../../experiments/psychoscript-widget/src/wire.rs"]
mod host_wire;
