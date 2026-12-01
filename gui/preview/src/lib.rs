#![cfg(target_arch = "wasm32")]

use slint::{ComponentHandle as _, Model, ModelRc, SharedString, VecModel};
use wasm_bindgen::prelude::*;

slint::include_modules!();

#[wasm_bindgen(js_namespace = ["window", "bkprPreviewBridge"])]
extern "C" {
    #[wasm_bindgen(js_name = isComparison)]
    fn is_comparison() -> bool;

    fn navigated(workspace: i32, pane: i32);

    fn created(workspace: i32, pane: i32, harness: i32);

    fn posted(workspace: i32, channel: i32, row: i32, text: &str);

    fn ready(show_view: JsValue, add_sample: JsValue, add_message: JsValue);
}

const CHANNELS: i32 = 2;

fn empty_lists<T: Clone + 'static>(count: usize) -> ModelRc<ModelRc<T>> {
    ModelRc::new(
        (0..count)
            .map(|_| ModelRc::new(VecModel::<T>::default()))
            .collect::<VecModel<_>>(),
    )
}

fn thread_row(workspace: i32, channel: i32) -> Option<usize> {
    if !(0..CHANNELS).contains(&channel) {
        return None;
    }
    usize::try_from(workspace.checked_mul(CHANNELS)?.checked_add(channel)?).ok()
}

fn append_row<T>(
    model: &ModelRc<T>,
    offset: usize,
    expected: Option<i32>,
    value: impl FnOnce(usize) -> T,
) -> Option<i32> {
    let row = model.row_count();
    let index = i32::try_from(offset + row).ok()?;
    // Both live mirrors and replays carry the original index. An app only
    // accepts the next row, so a replay cannot append a row it already has.
    if expected.is_some_and(|expected| expected != index) {
        return None;
    }
    model.insert_row(row, value(row)).ok()?;
    Some(index)
}

fn append_sample(
    app: &AppWindow,
    workspace: i32,
    harness: Harness,
    expected: Option<i32>,
) -> Option<i32> {
    let workspace = usize::try_from(workspace).ok()?;
    let seed = app.get_workspaces().row_data(workspace)?.panes;
    let primary = seed.row_data(0)?;
    let added = app.get_added_panes().row_data(workspace)?;
    let name = match harness {
        Harness::Codex => "Codex",
        Harness::Claude => "Claude",
        Harness::Shell => "Shell",
    };
    append_row(&added, seed.row_count(), expected, |row| PaneFixture {
        title: slint::format!("{name} sample {}", row + 1),
        harness,
        status: PaneState::Idle,
        ..primary
    })
}

fn append_message(
    app: &AppWindow,
    thread: usize,
    text: impl AsRef<str> + Into<SharedString>,
    expected: Option<i32>,
) -> Option<i32> {
    if text.as_ref().trim().is_empty() {
        return None;
    }
    let messages = app.get_posted_messages().row_data(thread)?;
    append_row(&messages, 0, expected, |_| text.into())
}

fn install_local_actions(app: &AppWindow, comparison: bool) {
    let workspaces = app.get_workspaces().row_count();
    let threads = workspaces * CHANNELS as usize;
    app.set_added_panes(empty_lists(workspaces));
    app.set_posted_messages(empty_lists(threads));
    app.set_drafts(ModelRc::new(VecModel::from(vec![
        SharedString::default();
        threads
    ])));

    let weak = app.as_weak();
    app.on_create_sample(move |workspace, harness| {
        let Some(pane) = weak
            .upgrade()
            .and_then(|app| append_sample(&app, workspace, harness, None))
        else {
            return -1;
        };
        if comparison {
            created(workspace, pane, harness as i32);
        }
        pane
    });

    let weak = app.as_weak();
    app.on_edit_draft(move |workspace, channel, text| {
        if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
            let drafts = app.get_drafts();
            if thread < drafts.row_count() {
                drafts.set_row_data(thread, text);
            }
        }
    });

    let weak = app.as_weak();
    app.on_post_sample(move |workspace, channel, text| {
        let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) else {
            return false;
        };
        let outbound = comparison.then(|| text.clone());
        let Some(row) = append_message(&app, thread, text, None) else {
            return false;
        };
        app.get_drafts().set_row_data(thread, SharedString::default());
        if let Some(text) = outbound {
            posted(workspace, channel, row, &text);
        }
        true
    });
}

fn connect_comparison(app: &AppWindow) {
    app.on_navigated(navigated);
    let weak = app.as_weak();
    let show_view = Closure::<dyn Fn(i32, i32)>::own_aborting(move |workspace, pane| {
        if let Some(app) = weak.upgrade() {
            app.invoke_show_view(workspace, pane);
        }
    });
    let weak = app.as_weak();
    let add_sample = Closure::<dyn Fn(i32, i32, i32)>::own_aborting(move |workspace, pane, id| {
        let harness = [Harness::Codex, Harness::Claude, Harness::Shell]
            .into_iter()
            .find(|harness| *harness as i32 == id);
        if let Some((app, harness)) = weak.upgrade().zip(harness) {
            append_sample(&app, workspace, harness, Some(pane));
        }
    });
    let weak = app.as_weak();
    let add_message = Closure::<dyn Fn(i32, i32, i32, String)>::own_aborting(
        move |workspace, channel, row, text| {
            if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
                append_message(&app, thread, text, Some(row));
            }
        },
    );
    ready(
        show_view.into_js_value(),
        add_sample.into_js_value(),
        add_message.into_js_value(),
    );
}

/// Displays the preview and hands control back to the browser.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsError> {
    let app = AppWindow::new()?;
    let comparison = is_comparison();
    install_local_actions(&app, comparison);
    if comparison {
        connect_comparison(&app);
    }
    app.run()?;
    Ok(())
}
