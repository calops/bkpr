#![cfg(target_os = "android")]

#[cfg(feature = "foreground")]
mod device_key;
#[cfg(feature = "foreground")]
mod foreground;

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    #[cfg(feature = "foreground")]
    let result = foreground::run(app);
    #[cfg(not(feature = "foreground"))]
    let result = slint::android::init(app)
        .map_err(|error| error.to_string())
        .and_then(|()| bkpr_mobile_preview::run_offline().map_err(|error| error.to_string()));
    if let Err(error) = result {
        eprintln!("Bkpr mobile preview: {error}");
    }
}
