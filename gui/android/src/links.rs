use crate::back::with_activity;
use jni::{JValue, jni_sig, jni_str};
use slint::android::AndroidApp;

/// Ask the exact Android activity to launch the validated external link handler.
pub(super) fn open(app: &AndroidApp, url: &str) -> jni::errors::Result<()> {
    with_activity(app, |env, activity| {
        let url = env.new_string(url)?;
        env.call_method(
            activity,
            jni_str!("openExternalLink"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&url)],
        )?
        .v()
    })
}
