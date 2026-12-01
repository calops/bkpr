#![cfg(target_arch = "wasm32")]

use slint::ComponentHandle as _;
use wasm_bindgen::prelude::*;

slint::include_modules!();

#[wasm_bindgen(js_namespace = ["window", "bkprPreviewBridge"])]
extern "C" {
    #[wasm_bindgen(js_name = isComparison)]
    fn is_comparison() -> bool;

    fn navigated(workspace: i32, pane: i32);

    fn ready(show_view: JsValue);
}

/// Displays the preview and hands control back to the browser.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsError> {
    let app = AppWindow::new()?;
    if is_comparison() {
        app.on_navigated(navigated);
        let weak = app.as_weak();
        let show_view = Closure::<dyn Fn(i32, i32)>::own_aborting(move |workspace, pane| {
            if let Some(app) = weak.upgrade() {
                app.invoke_show_view(workspace, pane);
            }
        });
        ready(show_view.into_js_value());
    }
    app.run()?;
    Ok(())
}
