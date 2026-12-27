use crate::{Bridge, reason::reason};
use anyhow::{Result, anyhow, ensure};
use bkpr_foreground_transport::DownloadedAttachment;
use bkpr_mobile_core::platform::{AttachmentExport, AttachmentExportObserver};
use jni::{
    Env, EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JObject, JString},
    sys::{jboolean, jlong},
};
use std::{
    collections::HashMap,
    os::fd::AsRawFd as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const MAX_PROGRESS_TRANSFERS: usize = 16;

type Listener = Arc<dyn Fn(FileEvent) + Send + Sync>;

struct Receiver {
    bridge: Bridge,
    listener: Listener,
    attached: bool,
    pick: Option<i64>,
}

/// The front end receiving results, with the owner ID its Java requests carry.
static LISTENER: Mutex<(jlong, Option<Receiver>)> = Mutex::new((0, None));

fn with_receiver<T>(owner: jlong, use_receiver: impl FnOnce(&mut Receiver) -> T) -> Option<T> {
    let mut current = LISTENER.lock().ok().filter(|current| current.0 == owner)?;
    current.1.as_mut().map(use_receiver)
}

/// A private copy of the document the user picked, deleted unless [`Self::keep`] is called.
#[derive(Debug)]
pub struct PickedFile {
    path: Option<PathBuf>,
    /// Display name.
    pub name: String,
    /// Reported MIME type.
    pub mime: String,
}

impl PickedFile {
    /// Borrow the private copy's path. The file lasts only while this handle owns it.
    pub fn path(&self) -> &Path {
        self.path.as_deref().unwrap()
    }

    /// Take over the private copy, which the caller must then delete.
    pub fn keep(mut self) -> (PathBuf, String, String) {
        (
            self.path.take().unwrap_or_default(),
            std::mem::take(&mut self.name),
            std::mem::take(&mut self.mime),
        )
    }
}

impl Drop for PickedFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A result from Android's document or folder picker, delivered on an arbitrary thread.
#[derive(Debug)]
pub enum FileEvent {
    /// The chosen download folder's name, empty for the system Downloads.
    DownloadFolder(String),
    /// The picker started for `request` finished; `None` if the user cancelled.
    Picked {
        /// The request passed to [`Files::pick`].
        request: i64,
        /// The picked document or a user-presentable failure.
        file: Result<Option<PickedFile>, String>,
    },
}

struct ProgressState {
    last: Option<Instant>,
    percent: i32,
}

/// Document picking, the download folder and saved downloads with their notifications.
#[derive(Clone)]
pub struct Files {
    bridge: Bridge,
    owner: jlong,
    progress: Arc<Mutex<HashMap<u64, ProgressState>>>,
}

impl Files {
    /// Send this front end's picker results to `listener`, replacing any earlier one, and
    /// report the current download folder.
    pub fn new(
        bridge: &Bridge,
        listener: impl Fn(FileEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        bridge.with(|env, bridge| register(env, bridge))?;
        let (owner, previous) = {
            let mut current = LISTENER
                .lock()
                .map_err(|_| anyhow!("Android file listener lock poisoned"))?;
            let old_owner = current.0;
            current.0 += 1;
            let previous = current.1.replace(Receiver {
                bridge: bridge.clone(),
                listener: Arc::new(listener),
                attached: false,
                pick: None,
            });
            (current.0, previous.map(|receiver| (old_owner, receiver)))
        };
        if let Some((old_owner, previous)) = previous
            && let Some(request) = previous.pick
        {
            cancel_picker(&previous.bridge, old_owner, request);
        }
        let files = Self {
            bridge: bridge.clone(),
            owner,
            progress: Arc::new(Mutex::new(HashMap::new())),
        };
        if let Err(error) = files.resume() {
            files.close();
            return Err(error.into());
        }
        Ok(files)
    }

    /// Serve a recreated Activity: call after [`Bridge::attach`] follows it.
    pub fn resume(&self) -> jni::errors::Result<()> {
        if with_receiver(self.owner, |_| ()).is_some() {
            self.bridge.with(|env, bridge| {
                env.call_method(
                    bridge,
                    jni_str!("initializeDownloads"),
                    jni_sig!("(J)V"),
                    &[JValue::Long(self.owner)],
                )?
                .v()
            })?;
            with_receiver(self.owner, |receiver| receiver.attached = true);
        }
        Ok(())
    }

    /// Withdraw a picker before replacing its Activity, without retiring the front end.
    /// The outstanding request, if any, completes as a cancellation.
    pub fn detach_picker(&self) {
        let pending = with_receiver(self.owner, |receiver| {
            receiver.attached = false;
            receiver
                .pick
                .take()
                .map(|request| (request, receiver.listener.clone()))
        })
        .flatten();
        if let Some((request, listener)) = pending {
            cancel_picker(&self.bridge, self.owner, request);
            listener(FileEvent::Picked {
                request,
                file: Ok(None),
            });
        }
    }

    /// Retire this front end and cancel its outstanding picker. Any late private copy is deleted.
    pub fn close(&self) {
        let receiver = LISTENER
            .lock()
            .ok()
            .filter(|current| current.0 == self.owner)
            .and_then(|mut current| current.1.take());
        if let Some(request) = receiver.and_then(|receiver| receiver.pick) {
            cancel_picker(&self.bridge, self.owner, request);
        }
    }

    /// Open the system document picker if no request is outstanding; the result carries `request`.
    pub fn pick(&self, request: i64) -> Result<()> {
        with_receiver(self.owner, |receiver| {
            ensure!(receiver.attached, "Android document picker unavailable");
            ensure!(
                receiver.pick.is_none(),
                "Another document picker is still open"
            );
            receiver.pick = Some(request);
            Ok(())
        })
        .ok_or_else(|| anyhow!("Android document picker unavailable"))??;
        let result = self.bridge.with(|env, bridge| {
            env.call_method(
                bridge,
                jni_str!("launchAttachmentPicker"),
                jni_sig!("(JJ)V"),
                &[JValue::Long(self.owner), JValue::Long(request)],
            )?
            .v()
        });
        if let Err(error) = result
            && self.take_pick(request)
        {
            return Err(anyhow!(
                "Could not launch Android document picker: {}",
                reason(&error)
            ));
        }
        Ok(())
    }

    /// Retire just this request. A request already delivered or replaced is unaffected.
    pub fn cancel_pick(&self, request: i64) {
        if self.take_pick(request) {
            cancel_picker(&self.bridge, self.owner, request);
        }
    }

    fn take_pick(&self, request: i64) -> bool {
        with_receiver(self.owner, |receiver| take_pick(receiver, request)).unwrap_or(false)
    }

    /// Whether this Android version offers the system Downloads without a chosen folder.
    pub fn system_downloads(&self) -> bool {
        self.bridge
            .with(|env, _| {
                env.get_static_field(
                    jni_str!("android/os/Build$VERSION"),
                    jni_str!("SDK_INT"),
                    jni_sig!("I"),
                )?
                .i()
            })
            .is_ok_and(|sdk| sdk >= 29)
    }

    /// Return to the system Downloads, or let the user choose a folder.
    pub fn configure_downloads(&self, use_default: bool) {
        self.call("download settings", |env, bridge| {
            env.call_method(
                bridge,
                jni_str!("configureDownloads"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(use_default)],
            )?
            .v()
        });
    }

    fn call(
        &self,
        label: &str,
        call: impl for<'local> FnOnce(&mut Env<'local>, &JObject<'static>) -> jni::errors::Result<()>,
    ) {
        if let Err(error) = self.bridge.with(call) {
            eprintln!("Android {label}: {error}");
        }
    }

    fn finish_progress(&self, transfer: u64) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.remove(&transfer);
        }
    }
}

impl AttachmentExportObserver for Files {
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
        self.call("download notification", |env, bridge| {
            let name = env.new_string(name)?;
            env.call_method(
                bridge,
                jni_str!("attachmentTransferStarted"),
                jni_sig!("(JLjava/lang/String;)V"),
                &[JValue::Long(transfer as jlong), JValue::Object(&name)],
            )?
            .v()
        });
    }

    fn progress(&self, transfer: u64, copied: u64, total: u64) {
        let percent = copied
            .min(total)
            .saturating_mul(100)
            .checked_div(total)
            .map_or(-1, |percent| percent as i32);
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
        self.call("download progress", |env, bridge| {
            env.call_method(
                bridge,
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
        self.call("download notification", |env, bridge| {
            env.call_method(
                bridge,
                jni_str!("attachmentTransferEnded"),
                jni_sig!("(J)V"),
                &[JValue::Long(transfer as jlong)],
            )?
            .v()
        });
    }
}

impl AttachmentExport for Files {
    fn save(&self, transfer: u64, attachment: &DownloadedAttachment) -> Result<()> {
        self.finish_progress(transfer);
        let accepted = self
            .bridge
            .with(|env, bridge| {
                let name = env.new_string(&attachment.name)?;
                let mime = env.new_string(&attachment.mime_type)?;
                env.call_method(
                    bridge,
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
            .map_err(|error: jni::errors::Error| {
                anyhow::anyhow!(
                    "Could not hand off the Android download: {}",
                    reason(&error)
                )
            })?;
        ensure!(accepted, "Android could not start another save");
        Ok(())
    }
}

fn cancel_picker(bridge: &Bridge, owner: jlong, request: jlong) {
    if let Err(error) = bridge.with(|env, bridge| {
        env.call_method(
            bridge,
            jni_str!("cancelAttachmentPicker"),
            jni_sig!("(JJ)V"),
            &[JValue::Long(owner), JValue::Long(request)],
        )?
        .v()
    }) {
        eprintln!("Android document picker cancellation: {error}");
    }
}

fn register(env: &mut Env<'_>, bridge: &JObject<'_>) -> jni::errors::Result<()> {
    let class = env.get_object_class(bridge)?;
    // SAFETY: these functions match ActivityBridge's instance methods and their JNI signatures.
    unsafe {
        env.register_native_methods(
            class,
            &[
                NativeMethod::from_raw_parts(
                    jni_str!("downloadFolderChanged"),
                    jni_str!("(JLjava/lang/String;)V"),
                    folder_changed as *mut _,
                ),
                NativeMethod::from_raw_parts(
                    jni_str!("attachmentPickerActive"),
                    jni_str!("(JJ)Z"),
                    attachment_picker_active as *mut _,
                ),
                NativeMethod::from_raw_parts(
                    jni_str!("attachmentPicked"),
                    jni_str!("(JJLjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
                    attachment_picked as *mut _,
                ),
            ],
        )
    }
}

fn take_pick(receiver: &mut Receiver, request: i64) -> bool {
    if receiver.pick != Some(request) {
        return false;
    }
    receiver.pick = None;
    true
}

fn current_source(env: &Env<'_>, source: &JObject<'_>, owner: jlong) -> jni::errors::Result<bool> {
    match with_receiver(owner, |receiver| receiver.bridge.clone()) {
        Some(bridge) => bridge.is_current(env, source),
        None => Ok(false),
    }
}

fn deliver(
    env: &Env<'_>,
    source: &JObject<'_>,
    owner: jlong,
    event: FileEvent,
) -> jni::errors::Result<()> {
    if current_source(env, source, owner)? {
        let listener = with_receiver(owner, |receiver| {
            if let FileEvent::Picked { request, .. } = &event
                && !take_pick(receiver, *request)
            {
                return None;
            }
            Some(receiver.listener.clone())
        })
        .flatten();
        if let Some(listener) = listener {
            listener(event);
        }
    }
    Ok(())
}

extern "system" fn attachment_picker_active(
    mut env: EnvUnowned<'_>,
    source: JObject<'_>,
    owner: jlong,
    request: jlong,
) -> jboolean {
    env.with_env(|env| -> jni::errors::Result<_> {
        Ok(current_source(env, &source, owner)?
            && with_receiver(owner, |receiver| receiver.pick == Some(request)).unwrap_or(false))
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}

extern "system" fn folder_changed(
    mut env: EnvUnowned<'_>,
    source: JObject<'_>,
    owner: jlong,
    label: JString<'_>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let label = label.try_to_string(env)?;
        deliver(env, &source, owner, FileEvent::DownloadFolder(label))
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}

extern "system" fn attachment_picked(
    mut env: EnvUnowned<'_>,
    source: JObject<'_>,
    owner: jlong,
    request: jlong,
    path: JString<'_>,
    name: JString<'_>,
    mime: JString<'_>,
    error: JString<'_>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let path = path.try_to_string(env)?;
        // Holds the private copy from here on, so a later failure still deletes it.
        let mut file = PickedFile {
            path: (!path.is_empty()).then(|| path.into()),
            name: String::new(),
            mime: String::new(),
        };
        file.name = name.try_to_string(env)?;
        file.mime = mime.try_to_string(env)?;
        let error = error.try_to_string(env)?;
        let file = if error.is_empty() {
            Ok(file.path.is_some().then_some(file))
        } else {
            Err(error)
        };
        deliver(env, &source, owner, FileEvent::Picked { request, file })
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}
