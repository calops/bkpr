#![cfg(target_os = "android")]

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    if let Err(error) = slint::android::init(app) {
        eprintln!("Bkpr mobile preview: cannot initialize Slint: {error}");
        return;
    }
    if let Err(error) = bkpr_mobile_preview::run_offline() {
        eprintln!("Bkpr mobile preview: {error}");
    }
}
