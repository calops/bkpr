#![cfg(target_os = "android")]

#[cfg(feature = "foreground")]
mod device_key;
#[cfg(feature = "foreground")]
mod foreground;

#[cfg(not(feature = "foreground"))]
fn offline(app: slint::android::AndroidApp) -> Result<(), slint::PlatformError> {
    use bkpr_mobile_preview::AppWindow;
    use slint::ComponentHandle as _;
    use slint::android::android_activity::{MainEvent, PollEvent};
    use std::{cell::RefCell, rc::Rc};

    let window = Rc::new(RefCell::new(slint::Weak::<AppWindow>::default()));
    let focus = window.clone();
    slint::android::init_with_event_listener(app, move |event| {
        if matches!(event, PollEvent::Main(MainEvent::GainedFocus))
            && let Some(view) = focus.borrow().upgrade()
        {
            view.invoke_restore_pane_focus();
        }
    })
    .map_err(|error| error.to_string())?;
    let view = bkpr_mobile_preview::offline_preview()?;
    window.replace(view.as_weak());
    view.run()
}

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    #[cfg(feature = "foreground")]
    let result = foreground::run(app);
    #[cfg(not(feature = "foreground"))]
    let result = offline(app).map_err(|error| error.to_string());
    if let Err(error) = result {
        eprintln!("Bkpr mobile preview: {error}");
    }
}
