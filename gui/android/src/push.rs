use anyhow::{Context, Result, anyhow, bail};
use bkpr_protocol::{PushRevision, PushSubscription};
use jni::{
    Env, EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JClass, JObject, JString},
    refs::{Global, Reference},
    signature::MethodSignature,
    strings::JNIStr,
    vm::JavaVM,
};
use serde::{Deserialize, de::DeserializeOwned};
use slint::android::AndroidApp;
use std::sync::{Arc, Mutex, Weak};

type Changed = Arc<dyn Fn() + Send + Sync>;
static CURRENT: Mutex<Weak<Platform>> = Mutex::new(Weak::new());

struct Platform {
    vm: JavaVM,
    bridge: Global<JClass<'static>>,
    context: Global<JObject<'static>>,
    activity: Global<JObject<'static>>,
    changed: Mutex<Option<Changed>>,
}

/// The Android connector has no SSH authority. Explicit commands and change receipts
/// are independent of whether the NativeActivity is alive when a message arrives.
#[derive(Clone)]
pub(super) struct PushPlatform(Arc<Platform>);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PushDistributor {
    pub id: String,
    pub label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PushChallenge {
    pub nonce: String,
    pub expires_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PushTap {
    pub instance: String,
    pub store_id: String,
    pub session_id: String,
    pub notification_id: String,
    #[serde(default)]
    pub destination: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub message_sequence: Option<u64>,
}

impl PushPlatform {
    /// Bind the native activity and a change callback, without choosing a distributor
    /// or registering on startup.
    pub(super) fn new(app: &AndroidApp) -> Result<Self> {
        // SAFETY: AndroidApp supplies the live process-owned VM and borrows the
        // global Activity reference until new global references are acquired here.
        let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
        let (bridge, context, activity) = vm
            .attach_current_thread_for_scope(|env| -> jni::errors::Result<_> {
                let raw = app.activity_as_ptr().cast();
                // SAFETY: the raw pointer is the Activity global borrowed from app.
                let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
                let activity: &JObject<'_> = activity.as_ref();
                let loader = env
                    .call_method(
                        activity,
                        jni_str!("getClassLoader"),
                        jni_sig!("()Ljava/lang/ClassLoader;"),
                        &[],
                    )?
                    .l()?;
                let name = env.new_string("dev.bkpr.android.PushBridge")?;
                let bridge = env
                    .call_method(
                        &loader,
                        jni_str!("loadClass"),
                        jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
                        &[JValue::Object(&name)],
                    )?
                    .l()?;
                let bridge = env.cast_local::<JClass>(bridge)?;
                // SAFETY: matches the static native PushBridge.dispatchChange ABI.
                unsafe {
                    env.register_native_methods(
                        &bridge,
                        &[NativeMethod::from_raw_parts(
                            jni_str!("dispatchChange"),
                            jni_str!("()V"),
                            dispatch_change as *mut _,
                        )],
                    )?;
                }
                let context = env
                    .call_method(
                        activity,
                        jni_str!("getApplicationContext"),
                        jni_sig!("()Landroid/content/Context;"),
                        &[],
                    )?
                    .l()?;
                env.call_static_method(&bridge, jni_str!("enableChanges"), jni_sig!("()V"), &[])?
                    .v()?;
                Ok((
                    env.new_global_ref(bridge)?,
                    env.new_global_ref(context)?,
                    env.new_global_ref(activity)?,
                ))
            })
            .map_err(|_| anyhow!("Could not initialize Android push connector"))?;
        let platform = Arc::new(Platform {
            vm,
            bridge,
            context,
            activity,
            changed: Mutex::new(None),
        });
        *CURRENT
            .lock()
            .map_err(|_| anyhow!("Android push connector lock poisoned"))? =
            Arc::downgrade(&platform);
        Ok(Self(platform))
    }

    pub(super) fn on_change(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut changed) = self.0.changed.lock() {
            *changed = Some(Arc::new(callback));
        }
    }

    pub(super) fn distributors(&self) -> Result<Vec<PushDistributor>> {
        decode(self.text(
            jni_str!("distributors"),
            jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
            [],
            None,
        )?)?
        .context("Android did not return UnifiedPush distributors")
    }

    pub(super) fn distributor_icon(
        &self,
        id: &str,
    ) -> Result<Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>> {
        let rgba = self.with_env(|env| {
            let id = env.new_string(id)?;
            let result = env
                .call_static_method(
                    &self.0.bridge,
                    jni_str!("distributorIcon"),
                    jni_sig!("(Landroid/content/Context;Ljava/lang/String;)[B"),
                    &[
                        JValue::Object(self.0.context.as_ref()),
                        JValue::Object(id.as_ref()),
                    ],
                )?
                .l()?;
            let array = env.cast_local::<jni::objects::JByteArray>(result)?;
            env.convert_byte_array(array)
        })?;
        Ok((rgba.len() == 64 * 64 * 4)
            .then(|| slint::SharedPixelBuffer::clone_from_slice(&rgba, 64, 64)))
    }

    pub(super) fn register(&self, instance: &str, distributor: &str, vapid: &str) -> Result<()> {
        command(self.text(
            jni_str!("register"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"),
            [instance, distributor, vapid],
            None,
        )?)
    }

    pub(super) fn unregister(&self, instance: &str) -> Result<()> {
        command(self.text(
            jni_str!("unregister"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    pub(super) fn pending_revoke(&self, instance: &str) -> Result<Option<PushRevision>> {
        decode(self.text(
            jni_str!("pendingRevoke"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    pub(super) fn prepare_revoke(&self, instance: &str, revision: &PushRevision) -> Result<()> {
        command(self.text(
            jni_str!("prepareRevoke"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, &revision.destination_id],
            Some(revision.generation.try_into().context("Invalid revoke generation")?),
        )?)
    }

    pub(super) fn resolve_revoke(
        &self,
        instance: &str,
        revision: &PushRevision,
        unregister: bool,
    ) -> Result<()> {
        let method = if unregister {
            jni_str!("finishRevoke")
        } else {
            jni_str!("cancelRevoke")
        };
        command(self.text(
            method,
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, &revision.destination_id],
            Some(revision.generation.try_into().context("Invalid revoke generation")?),
        )?)
    }

    pub(super) fn registration_status(&self, instance: &str) -> Result<Option<String>> {
        self.text(
            jni_str!("registrationStatus"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )
    }

    pub(super) fn endpoint(&self, instance: &str) -> Result<Option<PushSubscription>> {
        decode(self.text(
            jni_str!("endpoint"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    pub(super) fn challenge(
        &self,
        instance: &str,
        destination_id: &str,
        generation: u64,
    ) -> Result<Option<PushChallenge>> {
        decode(self.text(
            jni_str!("challenge"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, destination_id],
            Some(generation.try_into().context("Invalid challenge generation")?),
        )?)
    }

    pub(super) fn confirmed_destination(&self, instance: &str) -> Result<Option<PushRevision>> {
        decode(self.text(
            jni_str!("confirmedDestination"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    pub(super) fn mark_confirmed(
        &self,
        instance: &str,
        proof: &PushRevision,
        nonce: &str,
    ) -> Result<()> {
        command(self.text(
            jni_str!("markConfirmed"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, &proof.destination_id, nonce],
            Some(proof.generation.try_into().context("Invalid challenge generation")?),
        )?)
    }

    pub(super) fn take_tap(&self) -> Result<Option<PushTap>> {
        decode(self.text(
            jni_str!("takeTap"),
            jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
            [],
            None,
        )?)
    }

    pub(super) fn notifications_allowed(&self) -> Result<bool> {
        self.with_env(|env| {
            env.call_static_method(
                &self.0.bridge,
                jni_str!("notificationsAllowed"),
                jni_sig!("(Landroid/content/Context;)Z"),
                &[JValue::Object(self.0.context.as_ref())],
            )?
            .z()
        })
    }

    pub(super) fn request_permission(&self) -> Result<()> {
        self.activity_action(jni_str!("requestPermission"))
    }

    pub(super) fn open_distributor_listing(&self) -> Result<()> {
        self.activity_action(jni_str!("openDistributorListing"))
    }

    fn activity_action(&self, method: &JNIStr) -> Result<()> {
        self.with_env(|env| {
            env.call_static_method(
                &self.0.bridge,
                method,
                jni_sig!("(Ldev/bkpr/android/BkprActivity;)V"),
                &[JValue::Object(self.0.activity.as_ref())],
            )?
            .v()
        })
    }

    fn text<const N: usize>(
        &self,
        method: &JNIStr,
        signature: MethodSignature<'_, '_>,
        strings: [&str; N],
        generation: Option<i64>,
    ) -> Result<Option<String>> {
        self.with_env(|env| {
            let mut java_strings: [JString; N] = std::array::from_fn(|_| JString::default());
            for (slot, text) in java_strings.iter_mut().zip(strings) {
                *slot = env.new_string(text)?;
            }
            let mut args = [JValue::Void; 5];
            args[0] = JValue::Object(self.0.context.as_ref());
            for (index, string) in java_strings.iter().enumerate() {
                args[index + 1] = JValue::Object(string);
            }
            let mut len = N + 1;
            if let Some(generation) = generation {
                args[len] = JValue::Long(generation);
                len += 1;
            }
            let value = env
                .call_static_method(&self.0.bridge, method, signature, &args[..len])?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let string = env.cast_local::<JString>(value)?;
            Ok(Some(string.try_to_string(env)?))
        })
    }

    fn with_env<T>(
        &self,
        action: impl FnOnce(&mut Env<'_>) -> jni::errors::Result<T>,
    ) -> Result<T> {
        self.0
            .vm
            .attach_current_thread_for_scope(action)
            .map_err(|_| anyhow!("Android push connector operation failed"))
    }
}

fn decode<T: DeserializeOwned>(text: Option<String>) -> Result<Option<T>> {
    text.map(|text| {
        serde_json::from_str(&text).map_err(|_| anyhow!("Invalid Android push connector receipt"))
    })
    .transpose()
}

fn command(error: Option<String>) -> Result<()> {
    if let Some(error) = error {
        bail!(error);
    }
    Ok(())
}

extern "system" fn dispatch_change(_: EnvUnowned<'_>, _: JClass<'_>) {
    let platform = CURRENT.lock().ok().and_then(|current| current.upgrade());
    if let Some(callback) = platform.and_then(|platform| platform.changed.lock().ok()?.clone()) {
        callback();
    }
}
