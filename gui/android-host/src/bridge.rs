use jni::{
    Env,
    errors::{Error, Result},
    objects::JObject,
    refs::Global,
    vm::JavaVM,
};
use std::sync::{Arc, Mutex};

struct Inner {
    vm: JavaVM,
    object: Mutex<Option<Arc<Global<JObject<'static>>>>>,
}

/// The current Activity's `ActivityBridge`. Clones follow the Activity when it is recreated.
#[derive(Clone)]
pub struct Bridge(Arc<Inner>);

impl Bridge {
    /// A bridge without an Activity; calls fail until [`Self::attach`].
    pub fn new(vm: JavaVM) -> Self {
        Self(Arc::new(Inner {
            vm,
            object: Mutex::new(None),
        }))
    }

    /// Follow `bridge`, an instance of `dev.bkpr.android.ActivityBridge`.
    pub fn attach(&self, env: &mut Env<'_>, bridge: &JObject<'_>) -> Result<()> {
        let bridge = Arc::new(env.new_global_ref(bridge)?);
        let old = self
            .0
            .object
            .lock()
            .ok()
            .and_then(|mut current| current.replace(bridge));
        drop(old);
        Ok(())
    }

    /// Whether this Java callback comes from the attached Activity at the identity check.
    pub fn is_current(&self, env: &Env<'_>, source: &JObject<'_>) -> Result<bool> {
        let Some(snapshot) = self.activity() else {
            return Ok(false);
        };
        if !env.is_same_object(source, snapshot.as_ref().as_ref())? {
            return Ok(false);
        }
        Ok(self.0.object.lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|obj| Arc::ptr_eq(obj, &snapshot))
        }))
    }

    fn activity(&self) -> Option<Arc<Global<JObject<'static>>>> {
        self.0
            .object
            .lock()
            .ok()
            .and_then(|current| current.clone())
    }

    /// The process's Java VM.
    pub fn vm(&self) -> &JavaVM {
        &self.0.vm
    }

    pub(crate) fn with<T>(
        &self,
        call: impl for<'local> FnOnce(&mut Env<'local>, &JObject<'static>) -> Result<T>,
    ) -> Result<T> {
        self.try_with(call)
    }

    /// [`Self::with`] for calls that can also fail outside JNI.
    pub(crate) fn try_with<T, E: From<Error>>(
        &self,
        call: impl for<'local> FnOnce(&mut Env<'local>, &JObject<'static>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let bridge = self.activity().ok_or(Error::NullPtr("Android activity"))?;
        self.0
            .vm
            .attach_current_thread_for_scope(|env| call(env, bridge.as_ref().as_ref()))
    }
}
