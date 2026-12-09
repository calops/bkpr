use crate::back::with_activity;
use anyhow::{Result, ensure};
use bkpr_foreground_runtime::{DownloadedAttachment, PaneBrowser};
use bkpr_mobile_preview::ForegroundPane;
use jni::{
    EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JObject, JString},
    sys::jlong,
};
use slint::{ComponentHandle as _, Weak, android::AndroidApp};
use std::{
    cell::RefCell,
    os::fd::AsRawFd as _,
    path::PathBuf,
    sync::atomic::{AtomicI64, Ordering},
};

static NEXT_OWNER: AtomicI64 = AtomicI64::new(1);
thread_local! {
    static SETTINGS: RefCell<Option<(jlong, Weak<ForegroundPane>)>> = const { RefCell::new(None) };
}

/// The exact Slint window receiving download-folder settings from its Android activity.
pub(super) struct Binding(jlong);

impl Binding {
    pub(super) fn new(
        app: &AndroidApp,
        view: &ForegroundPane,
        browser: &PaneBrowser,
        private: PathBuf,
    ) -> jni::errors::Result<Self> {
        let owner = Self(NEXT_OWNER.fetch_add(1, Ordering::Relaxed));
        SETTINGS.replace(Some((owner.0, view.as_weak())));
        with_activity(app, |env, activity| {
            let class = env.get_object_class(activity)?;
            // SAFETY: folder_changed matches the instance method on BkprActivity.
            unsafe {
                env.register_native_methods(
                    class,
                    &[NativeMethod::from_raw_parts(
                        jni_str!("downloadFolderChanged"),
                        jni_str!("(JLjava/lang/String;)V"),
                        folder_changed as *mut _,
                    )],
                )?;
            }
            env.call_method(
                activity,
                jni_str!("initializeDownloads"),
                jni_sig!("(J)V"),
                &[JValue::Long(owner.0)],
            )?
            .v()
        })?;
        view.set_download_settings(true);
        view.set_system_downloads(AndroidApp::sdk_version() >= 29);
        let activity = app.clone();
        view.on_configure_downloads(move |use_default| {
            if let Err(error) = with_activity(&activity, |env, activity| {
                env.call_method(
                    activity,
                    jni_str!("configureDownloads"),
                    jni_sig!("(Z)V"),
                    &[JValue::Bool(use_default)],
                )?
                .v()
            }) {
                eprintln!("Opening Android download settings: {error}");
            }
        });
        let activity = app.clone();
        browser.configure_attachment_export(private, move |attachment| save(&activity, attachment));
        Ok(owner)
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        SETTINGS.with_borrow_mut(|current| {
            if current.as_ref().is_some_and(|(owner, _)| *owner == self.0) {
                current.take();
            }
        });
    }
}

extern "system" fn folder_changed(
    mut env: EnvUnowned<'_>,
    _: JObject<'_>,
    owner: jlong,
    label: JString<'_>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let label = label.try_to_string(env)?;
        let _ = slint::invoke_from_event_loop(move || {
            SETTINGS.with_borrow(|current| {
                if let Some((active, view)) = current
                    && *active == owner
                    && let Some(view) = view.upgrade()
                {
                    view.set_download_folder(label.into());
                }
            });
        });
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}

fn save(app: &AndroidApp, attachment: &DownloadedAttachment) -> Result<()> {
    let accepted = with_activity(app, |env, activity| {
        let name = env.new_string(&attachment.name)?;
        let mime = env.new_string(&attachment.mime_type)?;
        env.call_method(
            activity,
            jni_str!("exportAttachment"),
            jni_sig!("(ILjava/lang/String;Ljava/lang/String;)Z"),
            &[
                JValue::Int(attachment.file.as_raw_fd()),
                JValue::Object(&name),
                JValue::Object(&mime),
            ],
        )?
        .z()
    })
    .map_err(|error| anyhow::anyhow!("Could not hand off the Android download: {error}"))?;
    ensure!(accepted, "Android could not start another save");
    Ok(())
}
