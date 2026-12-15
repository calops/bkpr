use crate::back::with_activity;
use bkpr_foreground_runtime::PaneBrowser;
use bkpr_mobile_preview::ForegroundPane;
use jni::{
    EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JObject, JString},
    sys::jlong,
};
use slint::{ComponentHandle as _, Weak, android::AndroidApp};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::atomic::{AtomicI64, Ordering},
};

struct Cleanup(Option<PathBuf>);

impl Cleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

static NEXT_OWNER: AtomicI64 = AtomicI64::new(1);
thread_local! {
    static PICKERS: RefCell<Option<(jlong, Weak<ForegroundPane>)>> = const { RefCell::new(None) };
}

/// The exact Slint window receiving Android's OS document picker results.
pub(super) struct Binding(jlong);

impl Binding {
    pub(super) fn new(
        app: &AndroidApp,
        view: &ForegroundPane,
        browser: &PaneBrowser,
    ) -> jni::errors::Result<Self> {
        let owner = Self(NEXT_OWNER.fetch_add(1, Ordering::Relaxed));
        PICKERS.replace(Some((owner.0, view.as_weak())));
        with_activity(app, |env, activity| {
            let class = env.get_object_class(activity)?;
            // SAFETY: attachment_picked matches BkprActivity.attachmentPicked and its JNI signature.
            unsafe {
                env.register_native_methods(
                    class,
                    &[NativeMethod::from_raw_parts(
                        jni_str!("attachmentPicked"),
                        jni_str!("(JJLjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
                        attachment_picked as *mut _,
                    )],
                )?;
            }
            Ok::<_, jni::errors::Error>(())
        })?;
        let activity = app.clone();
        browser.configure_attachment_picker(move |pick_id| {
            with_activity(&activity, |env, activity| {
                env.call_method(
                    activity,
                    jni_str!("launchAttachmentPicker"),
                    jni_sig!("(JJ)V"),
                    &[JValue::Long(owner.0), JValue::Long(pick_id.into())],
                )?
                .v()
            })
            .map_err(|error| anyhow::anyhow!("Could not launch Android document picker: {error}"))
        });
        Ok(owner)
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        PICKERS.with_borrow_mut(|current| {
            if current.as_ref().is_some_and(|(owner, _)| *owner == self.0) {
                current.take();
            }
        });
    }
}

extern "system" fn attachment_picked(
    mut env: EnvUnowned<'_>,
    _: JObject<'_>,
    owner: jlong,
    request: jlong,
    path: JString<'_>,
    name: JString<'_>,
    mime: JString<'_>,
    error: JString<'_>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let path = path.try_to_string(env)?;
        let name = name.try_to_string(env)?;
        let mime = mime.try_to_string(env)?;
        let error = error.try_to_string(env)?;
        let cleanup = Cleanup((!path.is_empty()).then(|| PathBuf::from(&path)));
        let _ = slint::invoke_from_event_loop(move || {
            let mut cleanup = cleanup;
            PICKERS.with_borrow(|current| {
                if let Some((active, view)) = current
                    && *active == owner
                    && let Some(view) = view.upgrade()
                {
                    cleanup.disarm();
                    view.invoke_attachment_picked(
                        path.into(),
                        name.into(),
                        mime.into(),
                        error.into(),
                        request as i32,
                    );
                }
            });
        });
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}
