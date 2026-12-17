use crate::back::with_activity;
use anyhow::{Result, ensure};
use bkpr_foreground_runtime::{AttachmentExportObserver, DownloadedAttachment, PaneBrowser};
use bkpr_mobile_preview::ForegroundPane;
use jni::{
    EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JObject, JString},
    sys::jlong,
};
use slint::{ComponentHandle as _, Weak, android::AndroidApp};
use std::{
    cell::RefCell,
    collections::HashMap,
    os::fd::AsRawFd as _,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

static NEXT_OWNER: AtomicI64 = AtomicI64::new(1);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const MAX_PROGRESS_TRANSFERS: usize = 16;
thread_local! {
    static SETTINGS: RefCell<Option<(jlong, Weak<ForegroundPane>)>> = const { RefCell::new(None) };
}

struct ProgressState {
    last: Option<Instant>,
    percent: i32,
}

/// Bridges verified download progress into the exact Android activity and worker.
#[derive(Clone)]
struct DownloadPlatform {
    app: AndroidApp,
    progress: Arc<Mutex<HashMap<u64, ProgressState>>>,
}

impl DownloadPlatform {
    fn new(app: AndroidApp) -> Self {
        Self {
            app,
            progress: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn call(
        &self,
        label: &str,
        call: impl for<'local, 'object> FnOnce(
            &mut jni::Env<'local>,
            &JObject<'object>,
        ) -> jni::errors::Result<()>,
    ) {
        if let Err(error) = with_activity(&self.app, |env, activity| call(env, activity)) {
            eprintln!("Android {label}: {error}");
        }
    }

    fn finish_progress(&self, transfer: u64) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.remove(&transfer);
        }
    }
}

impl AttachmentExportObserver for DownloadPlatform {
    fn started(&self, transfer: u64, name: &str) {
        if let Ok(mut progress) = self.progress.lock() {
            if progress.len() >= MAX_PROGRESS_TRANSFERS {
                progress.clear();
            }
            progress.insert(
                transfer,
                ProgressState {
                    last: None,
                    percent: -1,
                },
            );
        }
        self.call("download notification", |env, activity| {
            let name = env.new_string(name)?;
            env.call_method(
                activity,
                jni_str!("attachmentTransferStarted"),
                jni_sig!("(JLjava/lang/String;)V"),
                &[JValue::Long(transfer as jlong), JValue::Object(&name)],
            )?
            .v()
        });
    }

    fn progress(&self, transfer: u64, copied: u64, total: u64) {
        let percent = if total == 0 {
            -1
        } else {
            (copied.min(total).saturating_mul(100) / total) as i32
        };
        let now = Instant::now();
        {
            let Ok(mut progress) = self.progress.lock() else {
                return;
            };
            let Some(state) = progress.get_mut(&transfer) else {
                return;
            };
            if state.percent == percent {
                return;
            }
            if let Some(last) = state.last
                && copied < total
                && now.duration_since(last) < PROGRESS_INTERVAL
            {
                return;
            }
            state.percent = percent;
            state.last = Some(now);
        }
        self.call("download progress", |env, activity| {
            env.call_method(
                activity,
                jni_str!("attachmentTransferProgress"),
                jni_sig!("(JJJ)V"),
                &[
                    JValue::Long(transfer as jlong),
                    JValue::Long(copied as jlong),
                    JValue::Long(total as jlong),
                ],
            )?
            .v()
        });
    }

    fn ended(&self, transfer: u64) {
        self.finish_progress(transfer);
        self.call("download notification", |env, activity| {
            env.call_method(
                activity,
                jni_str!("attachmentTransferEnded"),
                jni_sig!("(J)V"),
                &[JValue::Long(transfer as jlong)],
            )?
            .v()
        });
    }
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
        let platform = DownloadPlatform::new(app.clone());
        let export = platform.clone();
        browser.configure_attachment_export_with_observer(
            private,
            move |transfer, attachment| {
                export.finish_progress(transfer);
                save(&export.app, transfer, attachment)
            },
            platform,
        );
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

fn save(app: &AndroidApp, transfer: u64, attachment: &DownloadedAttachment) -> Result<()> {
    let accepted = with_activity(app, |env, activity| {
        let name = env.new_string(&attachment.name)?;
        let mime = env.new_string(&attachment.mime_type)?;
        env.call_method(
            activity,
            jni_str!("exportAttachment"),
            jni_sig!("(ILjava/lang/String;Ljava/lang/String;J)Z"),
            &[
                JValue::Int(attachment.file.as_raw_fd()),
                JValue::Object(&name),
                JValue::Object(&mime),
                JValue::Long(transfer as jlong),
            ],
        )?
        .z()
    })
    .map_err(|error| anyhow::anyhow!("Could not hand off the Android download: {error}"))?;
    ensure!(accepted, "Android could not start another save");
    Ok(())
}
