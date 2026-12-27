use bkpr_android_host::Bridge;
#[cfg(not(feature = "foreground"))]
use bkpr_mobile_preview::AppWindow as View;
#[cfg(feature = "foreground")]
use bkpr_mobile_preview::ForegroundPane as View;
use jni::{
    Env, EnvUnowned, JValue, NativeMethod, jni_sig, jni_str,
    objects::{JClass, JObject},
    refs::Global,
    sys::{jboolean, jfloat, jint, jlong},
    vm::JavaVM,
};
use slint::{
    ComponentHandle as _, Weak,
    android::{
        AndroidApp,
        android_activity::{MainEvent, PollEvent},
    },
};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicI64, Ordering},
};

static NEXT_OWNER: AtomicI64 = AtomicI64::new(1);
thread_local! {
    static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
}

enum Event {
    Started { edge: i32, from_touch: bool },
    Progressed(f32),
    Cancelled,
    Invoked,
}

struct Route {
    app: AndroidApp,
    owner: jlong,
    serial: jlong,
    view: Weak<View>,
    surface: bool,
    nested: bool,
}

impl Route {
    fn enabled(&self) -> bool {
        self.surface && self.nested
    }

    fn publish(&self, enabled: bool) -> jni::errors::Result<()> {
        with_activity(&self.app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("setBackRoute"),
                jni_sig!("(JZ)V"),
                &[JValue::Long(self.serial), JValue::Bool(enabled)],
            )?
            .v()
        })
    }
}

/// The exact Android Activity and Slint window that own app Back for this run.
pub(super) struct Binding(Option<jlong>);

impl Binding {
    pub(super) fn new(app: AndroidApp, view: &View) -> jni::errors::Result<Self> {
        if AndroidApp::sdk_version() < 33 {
            return Ok(Self(None));
        }
        with_activity(&app, |env, activity| {
            let class = env.get_object_class(activity)?;
            // NativeActivity loads the Rust library itself; register on its actual JVM
            // class instead of relying on symbol lookup through System.loadLibrary.
            // SAFETY: dispatch_back and BkprActivity.dispatchBack have the same static JNI ABI.
            unsafe {
                env.register_native_methods(
                    class,
                    &[NativeMethod::from_raw_parts(
                        jni_str!("dispatchBack"),
                        jni_str!("(JIIFZ)V"),
                        dispatch_back as *mut _,
                    )],
                )
            }
        })?;
        let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
        let route = Route {
            surface: app.native_window().is_some(),
            app,
            owner,
            serial: owner,
            view: view.as_weak(),
            nested: view.get_handle_back(),
        };
        route.publish(route.enabled())?;
        ROUTE.set(Some(route));
        view.set_platform_back(true);
        view.on_back_availability_changed(move |nested| {
            update_route(|route| {
                if route.owner == owner {
                    route.nested = nested;
                }
            });
        });
        Ok(Self(Some(owner)))
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        if let Some(owner) = self.0 {
            ROUTE.with_borrow_mut(|current| {
                if current.as_ref().is_some_and(|route| route.owner == owner)
                    && let Some(route) = current.take()
                    && let Err(error) = route.publish(false)
                {
                    eprintln!("Disabling Android Back: {error}");
                }
            });
        }
    }
}

pub(super) fn activity_event(event: &PollEvent<'_>) {
    match event {
        PollEvent::Main(MainEvent::InitWindow { .. }) => {
            update_route(|route| route.surface = true);
        }
        PollEvent::Main(MainEvent::TerminateWindow { .. }) => {
            update_route(|route| route.surface = false);
            cancel();
        }
        PollEvent::Main(
            MainEvent::LostFocus | MainEvent::Pause | MainEvent::Stop | MainEvent::Destroy,
        ) => {
            cancel();
        }
        _ => {}
    }
}

fn cancel() {
    let view = ROUTE.with_borrow(|current| current.as_ref().and_then(|route| route.view.upgrade()));
    if let Some(view) = view {
        view.invoke_back_interrupted();
    }
}

fn update_route(update: impl FnOnce(&mut Route)) {
    ROUTE.with_borrow_mut(|current| {
        if let Some(route) = current {
            let was_enabled = route.enabled();
            update(route);
            let enabled = route.enabled();
            if enabled != was_enabled {
                route.serial = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
                if let Err(error) = route.publish(enabled) {
                    eprintln!("Updating Android Back: {error}");
                }
            }
        }
    });
}

/// The shared Android services of the exact Activity this app instance belongs to.
pub(super) fn bridge(app: &AndroidApp) -> jni::errors::Result<Bridge> {
    // SAFETY: AndroidApp supplies the live, process-owned VM.
    let bridge = Bridge::new(unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) });
    with_activity(app, |env, activity| bridge.attach_activity(env, activity))?;
    Ok(bridge)
}

fn with_activity<T, E: From<jni::errors::Error>>(
    app: &AndroidApp,
    call: impl for<'local, 'object> FnOnce(&mut Env<'local>, &JObject<'object>) -> Result<T, E>,
) -> Result<T, E> {
    // SAFETY: AndroidApp supplies the live, process-owned VM and borrows the
    // Activity global reference for as long as app is held.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    vm.attach_current_thread_for_scope(|env| {
        let raw = app.activity_as_ptr().cast();
        let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
        call(env, activity.as_ref())
    })
}

extern "system" fn dispatch_back(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    owner: jlong,
    phase: jint,
    edge: jint,
    progress: jfloat,
    from_touch: jboolean,
) {
    let event = match phase {
        0 => Event::Started { edge, from_touch },
        1 => Event::Progressed(progress),
        2 => Event::Cancelled,
        3 => Event::Invoked,
        _ => return,
    };
    let _ = slint::invoke_from_event_loop(move || {
        let view = ROUTE.with_borrow(|current| {
            current.as_ref().and_then(|route| {
                if route.serial == owner && route.enabled() {
                    route.view.upgrade()
                } else {
                    None
                }
            })
        });
        if let Some(view) = view {
            match event {
                Event::Started { edge, from_touch } => {
                    if from_touch {
                        i_slint_backend_android_activity::yield_touch_to_system_back();
                    }
                    view.invoke_back_started(edge);
                }
                Event::Progressed(progress) => view.invoke_back_progressed(progress),
                Event::Cancelled => view.invoke_back_cancelled(),
                Event::Invoked => view.invoke_back_invoked(),
            }
        }
    });
}
