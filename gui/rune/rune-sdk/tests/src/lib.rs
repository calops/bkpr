//! Rune's own tests of the modules that Bkpr's patches change most: Android keys, the input
//! connection, the editor, caret following, and what a divided frame redraws. The modules and
//! tests are links into the prepared Rune source, over the runtime they drive, because Rune's
//! whole test binary needs about 24 GB of memory to build. No production code is stood in for;
//! four test modules that `machine.rs` declares are empty here.
#![cfg(test)]
#![allow(dead_code, unused_imports)]

extern crate rune_window as winit;

pub use rune_host::app;
pub use rune_runtime::edit::{Ime, RegionEdit, SeenText, TextEdit};
pub use rune_runtime::runtime::Runtime;
pub use rune_runtime::*;

/// Rune's own registration of painting, hit testing and platform services, before any test runs.
extern "C" fn register() {
    rune::ensure_el_hooks();
}

// SAFETY: ELF `.init_array` holds C-ABI function pointers called when the test binary loads. Rune
// registers the same tables from there in its own binaries.
#[expect(unsafe_code, reason = "runs before the test harness")]
#[used]
#[unsafe(link_section = ".init_array")]
static REGISTER: extern "C" fn() = register;

mod caret_follow;
mod composing_region_tests;
// As Rune's own `input::time` declares them.
mod input {
    pub use rune_host::input::chord;
    pub mod time {
        pub use rune_host::input::time::*;
        use crate::time::Instant;
        mod tests;
    }
}
mod platform {
    pub use rune_host::platform::{languages, text_scale};
    pub mod text_offsets;
    pub mod android {
        pub mod editor;
        #[path = "host/ime.rs"]
        mod host_ime;
        mod ime_session_tests;
        mod ime_sync_tests;
        pub mod ime_window;
        mod ime_window_tests;
        pub mod input;
        pub mod key_order;
        mod input_tests;
        pub mod machine;
        pub mod memory;
        mod surface {
            mod retained;
        }
        pub mod touch;
    }
}
