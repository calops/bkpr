#![cfg(target_os = "android")]

mod back;
mod links;

#[cfg(feature = "foreground")]
mod clipboard;

#[cfg(feature = "foreground")]
mod attachments;
#[cfg(feature = "foreground")]
mod device_key;
#[cfg(feature = "foreground")]
mod downloads;
#[cfg(feature = "foreground")]
mod foreground;
#[cfg(feature = "foreground")]
mod push;

#[cfg(not(feature = "foreground"))]
fn offline(app: slint::android::AndroidApp) -> Result<(), String> {
    use bkpr_mobile_preview::AppWindow;
    use slint::ComponentHandle as _;
    use slint::android::android_activity::{MainEvent, PollEvent};
    use std::{cell::RefCell, rc::Rc};

    let window = Rc::new(RefCell::new(slint::Weak::<AppWindow>::default()));
    let focus = window.clone();
    slint::android::init_with_event_listener(app.clone(), move |event| {
        back::activity_event(event);
        if matches!(event, PollEvent::Main(MainEvent::GainedFocus))
            && let Some(view) = focus.borrow().upgrade()
        {
            view.invoke_restore_pane_focus();
        }
    })
    .map_err(|error| error.to_string())?;
    let view = bkpr_mobile_preview::offline_preview().map_err(|error| error.to_string())?;
    let link_app = app.clone();
    view.on_open_link(move |_, url| {
        let Some(url) = bkpr_mobile_preview::external_link_url(&url) else {
            return;
        };
        if let Err(error) = links::open(&link_app, &url) {
            eprintln!("Bkpr mobile preview: {error}");
        }
    });
    let _back = back::Binding::new(app, &view).map_err(|error| error.to_string())?;
    window.replace(view.as_weak());
    view.run().map_err(|error| error.to_string())
}

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    #[cfg(feature = "foreground")]
    let result = foreground::run(app);
    #[cfg(not(feature = "foreground"))]
    let result = offline(app);
    if let Err(error) = result {
        eprintln!("Bkpr mobile preview: {error}");
    }
}
