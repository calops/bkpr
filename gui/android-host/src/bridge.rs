use jni::{
    Env, JValue,
    errors::{Error, Result},
    jni_sig, jni_str,
    objects::{JClass, JObject},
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

    /// The app's class `name`, which only its own loader finds, and its application context.
    pub(crate) fn class<'local>(
        env: &mut Env<'local>,
        bridge: &JObject<'_>,
        name: &str,
    ) -> Result<(JClass<'local>, JObject<'local>)> {
        let owner = env.get_object_class(bridge)?;
        let loader = env
            .call_method(
                &owner,
                jni_str!("getClassLoader"),
                jni_sig!("()Ljava/lang/ClassLoader;"),
                &[],
            )?
            .l()?;
        let name = env.new_string(name)?;
        let class = env
            .call_method(
                &loader,
                jni_str!("loadClass"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
                &[JValue::Object(&name)],
            )?
            .l()?;
        let context = env
            .call_method(
                bridge,
                jni_str!("context"),
                jni_sig!("()Landroid/content/Context;"),
                &[],
            )?
            .l()?;
        Ok((env.cast_local::<JClass>(class)?, context))
    }

    /// The process's Java VM.
    pub fn vm(&self) -> &JavaVM {
        &self.0.vm
    }

    /// Lay paper over the status bar and the navigation bar. Each entry gives the bar's height in
    /// pixels (0 for none), the paper's height and straight ARGB outside and inside the rounded
    /// `route` (`[left, top, right, bottom, radius]` in pixels). With `exact`, Android applies the
    /// drawn pose without another fade. Calls off the main thread post without waiting for it.
    pub fn paper_bars(
        &self,
        [
            [status, status_height, status_color, status_inside],
            [
                navigation,
                navigation_height,
                navigation_color,
                navigation_inside,
            ],
        ]: [[i32; 4]; 2],
        [left, top, right, bottom, radius]: [f32; 5],
        exact: bool,
    ) -> Result<()> {
        self.with(|env, bridge| {
            env.call_method(
                bridge,
                jni_str!("paperBars"),
                jni_sig!("(IIIIIIIIFFFFFZ)V"),
                &[
                    JValue::Int(status),
                    JValue::Int(status_height),
                    JValue::Int(status_color),
                    JValue::Int(status_inside),
                    JValue::Int(navigation),
                    JValue::Int(navigation_height),
                    JValue::Int(navigation_color),
                    JValue::Int(navigation_inside),
                    JValue::Float(left),
                    JValue::Float(top),
                    JValue::Float(right),
                    JValue::Float(bottom),
                    JValue::Float(radius),
                    JValue::Bool(exact),
                ],
            )?
            .v()
        })
    }

    /// Request Android activation of a validated HTTP(S) chat link. Does not wait for UI dispatch.
    pub fn open_chat_web_link(&self, url: &str) -> Result<()> {
        self.with(|env, bridge| {
            let url = env.new_string(url)?;
            env.call_method(
                bridge,
                jni_str!("openChatWebLink"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(&url)],
            )?
            .v()
        })
    }

    /// Dismiss the attached Activity's chat web surface, if shown. Does not wait for UI dispatch.
    pub fn close_chat_web_link(&self) -> Result<()> {
        self.with(|env, bridge| {
            env.call_method(bridge, jni_str!("closeChatWebLink"), jni_sig!("()V"), &[])?
                .v()
        })
    }

    /// Read the test app's frame-counter switch at startup.
    pub fn preview_fps_enabled(&self) -> Result<bool> {
        self.with(|env, bridge| {
            env.call_method(bridge, jni_str!("previewFpsEnabled"), jni_sig!("()Z"), &[])?
                .z()
        })
    }

    /// Show a submitted frame rate on the UI thread, zero for idle or `None` to hide.
    /// Only a user change of the switch should set `save`.
    pub fn preview_fps(&self, rate: Option<i32>, save: bool) -> Result<()> {
        self.with(|env, bridge| {
            env.call_method(
                bridge,
                jni_str!("previewFps"),
                jni_sig!("(IZ)V"),
                &[JValue::Int(rate.unwrap_or(-1)), JValue::Bool(save)],
            )?
            .v()
        })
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
