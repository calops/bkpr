#![cfg(target_arch = "wasm32")]

use slint::ComponentHandle as _;
use wasm_bindgen::prelude::*;

slint::include_modules!();

/// Displays the preview and hands control back to the browser.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsError> {
    AppWindow::new()?.run()?;
    Ok(())
}
