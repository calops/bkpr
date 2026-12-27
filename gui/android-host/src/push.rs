use crate::Bridge;
use anyhow::{Context, Result, anyhow, bail};
use bkpr_mobile_core::push::{
    DISTRIBUTOR_ICON, PushChallenge, PushDistributor, PushPlatform, PushTap,
};
use bkpr_protocol::{PushRevision, PushSubscription};
use jni::{
    Env, EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JClass, JObject, JString},
    refs::{Global, Reference},
    signature::MethodSignature,
    strings::JNIStr,
};
use serde::{Deserialize, de::DeserializeOwned};
use std::sync::{Arc, Mutex};

type Changed = Arc<dyn Fn() + Send + Sync>;
static CHANGED: Mutex<Option<Changed>> = Mutex::new(None);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installed {
    id: String,
    label: String,
}

struct Connector {
    bridge: Bridge,
    class: Global<JClass<'static>>,
    context: Global<JObject<'static>>,
}

/// The app's UnifiedPush connector. It has no SSH authority, and its registrations and
/// receipts outlive the Activity.
#[derive(Clone)]
pub struct Push(Arc<Connector>);

impl Push {
    /// Bind the connector without choosing a distributor or registering. `changed` runs on an
    /// arbitrary thread whenever the connector's state changes.
    pub fn new(bridge: &Bridge, changed: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let (class, context) = bridge
            .with(|env, object| -> jni::errors::Result<_> {
                let owner = env.get_object_class(object)?;
                let loader = env
                    .call_method(
                        &owner,
                        jni_str!("getClassLoader"),
                        jni_sig!("()Ljava/lang/ClassLoader;"),
                        &[],
                    )?
                    .l()?;
                let name = env.new_string("dev.bkpr.android.PushBridge")?;
                let class = env
                    .call_method(
                        &loader,
                        jni_str!("loadClass"),
                        jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
                        &[JValue::Object(&name)],
                    )?
                    .l()?;
                let class = env.cast_local::<JClass>(class)?;
                // SAFETY: matches the static native PushBridge.dispatchChange ABI.
                unsafe {
                    env.register_native_methods(
                        &class,
                        &[NativeMethod::from_raw_parts(
                            jni_str!("dispatchChange"),
                            jni_str!("()V"),
                            dispatch_change as *mut _,
                        )],
                    )?;
                }
                let context = env
                    .call_method(
                        object,
                        jni_str!("context"),
                        jni_sig!("()Landroid/content/Context;"),
                        &[],
                    )?
                    .l()?;
                env.call_static_method(&class, jni_str!("enableChanges"), jni_sig!("()V"), &[])?
                    .v()?;
                Ok((env.new_global_ref(class)?, env.new_global_ref(context)?))
            })
            .map_err(|_| anyhow!("Could not initialize Android push connector"))?;
        *CHANGED
            .lock()
            .map_err(|_| anyhow!("Android push connector lock poisoned"))? =
            Some(Arc::new(changed));
        Ok(Self(Arc::new(Connector {
            bridge: bridge.clone(),
            class,
            context,
        })))
    }

    /// Open the store listing of a suggested distributor.
    pub fn open_distributor_listing(&self) -> Result<()> {
        self.0
            .bridge
            .with(|env, bridge| {
                env.call_method(
                    bridge,
                    jni_str!("openDistributorListing"),
                    jni_sig!("()V"),
                    &[],
                )?
                .v()
            })
            .map_err(failed)
    }

    fn distributor_icon(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let rgba = self.with_env(|env| {
            let id = env.new_string(id)?;
            let result = env
                .call_static_method(
                    &self.0.class,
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
        let side = DISTRIBUTOR_ICON as usize;
        Ok((rgba.len() == side * side * 4).then_some(rgba))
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
                .call_static_method(&self.0.class, method, signature, &args[..len])?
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
            .bridge
            .vm()
            .attach_current_thread_for_scope(action)
            .map_err(failed)
    }
}

impl PushPlatform for Push {
    fn distributors(&self) -> Result<Vec<PushDistributor>> {
        let installed: Vec<Installed> = decode(self.text(
            jni_str!("distributors"),
            jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
            [],
            None,
        )?)?
        .context("Android did not return UnifiedPush distributors")?;
        Ok(installed
            .into_iter()
            .map(|Installed { id, label }| PushDistributor {
                icon: self.distributor_icon(&id).ok().flatten(),
                id,
                label,
            })
            .collect())
    }

    fn register(&self, instance: &str, distributor: &str, vapid: &str) -> Result<()> {
        command(self.text(
            jni_str!("register"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"),
            [instance, distributor, vapid],
            None,
        )?)
    }

    fn unregister(&self, instance: &str) -> Result<()> {
        command(self.text(
            jni_str!("unregister"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    fn pending_revoke(&self, instance: &str) -> Result<Option<PushRevision>> {
        decode(self.text(
            jni_str!("pendingRevoke"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    fn prepare_revoke(&self, instance: &str, revision: &PushRevision) -> Result<()> {
        command(self.text(
            jni_str!("prepareRevoke"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, &revision.destination_id],
            Some(revision.generation.try_into().context("Invalid revoke generation")?),
        )?)
    }

    fn resolve_revoke(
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

    fn registration_status(&self, instance: &str) -> Result<Option<String>> {
        self.text(
            jni_str!("registrationStatus"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )
    }

    fn endpoint(&self, instance: &str) -> Result<Option<PushSubscription>> {
        decode(self.text(
            jni_str!("endpoint"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    fn challenge(
        &self,
        instance: &str,
        destination: &str,
        generation: u64,
    ) -> Result<Option<PushChallenge>> {
        decode(self.text(
            jni_str!("challenge"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, destination],
            Some(generation.try_into().context("Invalid challenge generation")?),
        )?)
    }

    fn confirmed_destination(&self, instance: &str) -> Result<Option<PushRevision>> {
        decode(self.text(
            jni_str!("confirmedDestination"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
            [instance],
            None,
        )?)
    }

    fn mark_confirmed(&self, instance: &str, proof: &PushRevision, nonce: &str) -> Result<()> {
        command(self.text(
            jni_str!("markConfirmed"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;"),
            [instance, &proof.destination_id, nonce],
            Some(proof.generation.try_into().context("Invalid challenge generation")?),
        )?)
    }

    fn take_tap(&self) -> Result<Option<PushTap>> {
        decode(self.text(
            jni_str!("takeTap"),
            jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"),
            [],
            None,
        )?)
    }

    fn notifications_allowed(&self) -> Result<bool> {
        self.with_env(|env| {
            env.call_static_method(
                &self.0.class,
                jni_str!("notificationsAllowed"),
                jni_sig!("(Landroid/content/Context;)Z"),
                &[JValue::Object(self.0.context.as_ref())],
            )?
            .z()
        })
    }

    fn request_permission(&self) -> Result<()> {
        self.0
            .bridge
            .with(|env, bridge| {
                env.call_static_method(
                    &self.0.class,
                    jni_str!("requestPermission"),
                    jni_sig!("(Ldev/bkpr/android/ActivityBridge;)V"),
                    &[JValue::Object(bridge)],
                )?
                .v()
            })
            .map_err(failed)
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

fn failed(_: jni::errors::Error) -> anyhow::Error {
    anyhow!("Android push connector operation failed")
}

extern "system" fn dispatch_change(_: EnvUnowned<'_>, _: JClass<'_>) {
    let changed = CHANGED.lock().ok().and_then(|changed| changed.clone());
    if let Some(changed) = changed {
        changed();
    }
}
