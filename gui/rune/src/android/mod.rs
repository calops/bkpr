//! Android entry point. `dev.bkpr.android.BkprActivity`, a subclass of Rune's Kotlin host, loads
//! this library and attaches the shared Java services before Rune starts.
//!
//! Rune keeps its JavaVM private, so this module exports `JNI_OnLoad` itself: it keeps the VM
//! for those services and then hands over to Rune's own loader exactly as `rune::android_main!`
//! would.

#[cfg(feature = "preview-fps")]
pub(crate) mod fps;

use crate::app;
use crate::appearance::GlassBlur;
use crate::glass_plan;
use crate::identity::{DeviceKey, Identities};
use crate::model::{Event, UploadSource};
use crate::worker::{BarFrame, Device, PushService, Services, Sink};
use anyhow::{Context, Result};
use bkpr_android_host::{Bridge, DeviceKeys, FileEvent, Files, Push};
use bkpr_foreground_transport::UserIdentity;
use bkpr_mobile_core::push::PushTap;
use jni::objects::{JClass, JObject, JString};
use jni::sys::jboolean;
use jni::{EnvUnowned, errors::LogErrorAndDefault, vm::JavaVM};
use rune::android::{BlurRegion, ForegroundSplit};
use rune::render::Instance;
use std::path::PathBuf;
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// App-private file holding the saved hosts, as the Slint releases up to v0.23.0 stored them.
const HOSTS: &str = "host-profile.json";

static BRIDGE: OnceLock<Bridge> = OnceLock::new();
/// Activity events go to the running app, or are handed to its initial view if launching cold.
static ACTIVITY: Mutex<Activity> = Mutex::new(Activity {
    active: None,
    pending_alert: None,
});
/// The latest keyboard state, read once at start.
static HARDWARE_KEYBOARD: AtomicBool = AtomicBool::new(false);
/// The latest paper over the system bars, for an Activity attached later.
static BAR_PAPERS: Mutex<Option<(BarFrame, bool)>> = Mutex::new(None);

struct Activity {
    active: Option<Active>,
    pending_alert: Option<PushTap>,
}

struct Active {
    sink: Sink,
    files: Option<Files>,
}

fn current_files() -> Option<Files> {
    ACTIVITY
        .lock()
        .unwrap()
        .active
        .as_ref()
        .and_then(|app| app.files.clone())
}

fn retire() {
    *BAR_PAPERS.lock().unwrap() = None;
    let old = ACTIVITY.lock().unwrap().active.take();
    if let Some(files) = old.and_then(|app| app.files) {
        files.close();
    }
}

fn activity_event(event: Event) {
    let sink = ACTIVITY
        .lock()
        .unwrap()
        .active
        .as_ref()
        .map(|app| app.sink.clone());
    if let Some(sink) = sink {
        sink(event);
    }
}

fn hardware_keyboard(present: bool) {
    if HARDWARE_KEYBOARD.swap(present, Ordering::Relaxed) != present {
        activity_event(Event::HardwareKeyboard(present));
    }
}

/// `ActivityBridge.currentChatWebActivity`: reject queued work from a replaced Activity.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_ActivityBridge_currentChatWebActivity<'local>(
    mut env: EnvUnowned<'local>,
    source: JObject<'local>,
) -> jboolean {
    env.with_env(|env| BRIDGE.get().unwrap().is_current(env, &source))
        .resolve::<LogErrorAndDefault>()
}

/// `ActivityBridge.chatWebVisibilityChanged`: only the attached Activity may report its cover.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_ActivityBridge_chatWebVisibilityChanged<'local>(
    mut env: EnvUnowned<'local>,
    source: JObject<'local>,
    visible: jboolean,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        if BRIDGE.get().unwrap().is_current(env, &source)? {
            activity_event(Event::ChatWebVisibility(visible));
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

fn exported(key: &bkpr_android_host::DeviceKey) -> DeviceKey {
    DeviceKey {
        fingerprint: key.fingerprint().to_owned(),
        public_line: Some(key.public_line().to_owned()),
    }
}

impl Identities for DeviceKeys {
    fn load(&self) -> Result<Option<DeviceKey>> {
        Ok(self.load()?.as_ref().map(exported))
    }

    fn create(&self) -> Result<DeviceKey> {
        self.generate().map(|key| exported(&key))
    }

    fn can_create(&self) -> bool {
        true
    }

    fn identity(&self, fingerprint: &str) -> Result<UserIdentity> {
        self.identity(fingerprint)
    }

    fn forget(&self) -> Result<()> {
        self.forget()
    }
}

struct Phone {
    bridge: Bridge,
    files: Files,
    push: Option<Push>,
}

fn paper_bars(bridge: &Bridge, frame: BarFrame, exact: bool) {
    let rect = frame.split.map_or([0.0; 5], |split| {
        let [left, top, right, bottom] = split.bounds;
        [left, top, right, bottom, split.radius]
    });
    let papers = std::array::from_fn(|edge| {
        let paper = frame.edges[edge];
        let inside = frame.split.map_or(paper.color, |split| split.inside[edge]);
        [paper.bar, paper.height, paper.color, inside].map(|part| part as i32)
    });
    if let Err(error) = bridge.paper_bars(papers, rect, exact) {
        eprintln!("bkpr-rune: system bars: {error}");
    }
}

/// Divides a painted frame between the page, which Android blurs, and the foreground above it.
fn divide(records: &[Instance]) -> Option<ForegroundSplit> {
    let plan = glass_plan::plan(records)?;
    let (split, own) = plan.divide(records);
    let regions = plan.regions.iter().map(|region| BlurRegion {
        bounds: region.bounds,
        radii: region.radii,
        alpha: region.alpha,
        sigma: region.sigma,
    });
    Some(ForegroundSplit {
        split,
        records: own,
        regions: regions.collect(),
        dialog: plan.dialog,
    })
}

impl Device for Phone {
    fn open_chat_web_link(&self, url: &str) -> Result<()> {
        self.bridge.open_chat_web_link(url)?;
        Ok(())
    }

    fn close_chat_web_link(&self) {
        if let Err(error) = self.bridge.close_chat_web_link() {
            eprintln!("bkpr-rune: couldn't dismiss the web surface: {error}");
        }
    }

    fn configure_downloads(&self, system: bool) {
        self.files.configure_downloads(system);
    }

    fn pick_attachment(&self, request: i64) -> Result<()> {
        self.files.pick(request)
    }

    fn cancel_attachment_pick(&self, request: i64) {
        self.files.cancel_pick(request);
    }

    fn paper_bars(&self, papers: BarFrame, exact: bool) {
        *BAR_PAPERS.lock().unwrap() = Some((papers, exact));
        paper_bars(&self.bridge, papers, exact);
    }

    fn glass_blur(&self) -> GlassBlur {
        if rune::android::supports_blur_regions() {
            GlassBlur::System
        } else {
            GlassBlur::Unavailable
        }
    }

    fn system_glass(&self, on: bool) {
        rune::android::set_foreground_planner(on.then_some(divide));
    }

    fn open_distributor_listing(&self) {
        if let Some(push) = &self.push
            && let Err(error) = push.open_distributor_listing()
        {
            eprintln!("bkpr-rune: {error:#}");
        }
    }
}

fn services(bridge: &Bridge, private: PathBuf, sink: Sink) -> Result<Services> {
    let cache = rune::android::cache_dir()
        .unwrap_or_else(|| private.clone())
        .join("transfers");
    // A failure here surfaces later as an honest staging or download error.
    let _ = std::fs::create_dir_all(&cache);
    let owner = Arc::downgrade(&sink);
    let initial_alert = {
        let mut activity = ACTIVITY.lock().unwrap();
        activity.active = Some(Active { sink, files: None });
        activity.pending_alert.take()
    };
    let dispatch = move |event| {
        let sink = ACTIVITY
            .lock()
            .unwrap()
            .active
            .as_ref()
            .filter(|app| std::ptr::addr_eq(Arc::as_ptr(&app.sink), owner.as_ptr()))
            .map(|app| app.sink.clone());
        if let Some(sink) = sink {
            sink(event);
        }
    };
    let file_event = dispatch.clone();
    let files = Files::new(bridge, move |event| {
        file_event(match event {
            FileEvent::DownloadFolder(label) => Event::DownloadFolder(label),
            FileEvent::Picked { request, file } => Event::AttachmentPicked {
                request,
                file: file.map(|file| file.map(UploadSource::Staged)),
            },
        });
    })?;
    ACTIVITY.lock().unwrap().active.as_mut().unwrap().files = Some(files.clone());
    let push = Push::new(bridge, move || dispatch(Event::PushChanged)).ok();
    let widgets = bkpr_android_host::Widgets::new(bridge)
        .inspect_err(|error| eprintln!("Android: widgets can't run: {error:#}"));
    Ok(Services {
        store: Some(private.join(HOSTS)),
        appearance: Some(private.join(crate::appearance::FILE)),
        exports: Some(Arc::new(files.clone())),
        system_downloads: files.system_downloads(),
        clipboard: Some(Arc::new(bridge.clone())),
        hardware_keyboard: HARDWARE_KEYBOARD.load(Ordering::Relaxed),
        initial_alert,
        push: match &push {
            Some(push) => PushService::Ready(Arc::new(push.clone())),
            None => PushService::Unavailable("Android UnifiedPush connector unavailable."),
        },
        device: Some(Arc::new(Phone {
            bridge: bridge.clone(),
            files,
            push,
        })),
        widgets: widgets.ok().map(|widgets| Arc::new(widgets) as _),
        ..Services::new(
            Arc::new(DeviceKeys::new(bridge.vm().clone(), private)),
            cache,
        )
    })
}

fn run() -> Result<()> {
    let bridge = BRIDGE.get().context("Android host unavailable")?;
    let private = rune::android::files_dir().context("Android app files unavailable")?;
    app::live_app(|sink| services(bridge, private, sink))?
        // Rune retires the previous app before starting its replacement, but not on reattach.
        .on_quit(|_, _| retire())
        .try_run()
        .map_err(anyhow::Error::msg)
}

fn start() {
    retire();
    if let Err(error) = run() {
        retire();
        // Without its services the app could only show invented data; ending is honest.
        panic!("Bkpr could not start: {error:#}");
    }
}

/// `BkprActivity.attach`: use the services of a new Activity.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_BkprActivity_attach<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    services: JObject<'local>,
    keyboard: jboolean,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        // `JNI_OnLoad` ran before any native method could be called.
        let bridge = BRIDGE.get().unwrap();
        let files = current_files();
        if let Some(files) = &files {
            files.detach_picker();
        }
        bridge.attach(env, &services)?;
        activity_event(Event::ChatWebVisibility(false));
        hardware_keyboard(keyboard);
        let papers = *BAR_PAPERS.lock().unwrap();
        if let Some((papers, exact)) = papers {
            paper_bars(bridge, papers, exact);
        }
        if let Some(files) = files {
            files.resume()?;
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

/// `BkprActivity.notificationTapped`: an exact activation admitted by the private tap Activity.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_BkprActivity_notificationTapped<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    destination: JString<'local>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let text = destination.try_to_string(env)?;
        if let Ok(tap) = serde_json::from_str::<PushTap>(&text) {
            let sink = {
                let mut activity = ACTIVITY.lock().unwrap();
                let Some(active) = &activity.active else {
                    activity.pending_alert = Some(tap);
                    return Ok(());
                };
                active.sink.clone()
            };
            sink(Event::NotificationTapped(tap));
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

/// `BkprActivity.hardwareKeyboardChanged`.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_bkpr_android_BkprActivity_hardwareKeyboardChanged<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    source: JObject<'local>,
    present: jboolean,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        if BRIDGE.get().unwrap().is_current(env, &source)? {
            hardware_keyboard(present);
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

/// Library entry called by ART from `System.loadLibrary`.
///
/// # Safety
///
/// Only ART may call this, with the process-lifetime `JavaVM*` it supplies.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(vm: *mut c_void, _reserved: *mut c_void) -> i32 {
    if !vm.is_null() {
        // SAFETY: ART passes the valid, process-lifetime `JavaVM*`; the wrapper does not own it.
        let _ = BRIDGE.set(Bridge::new(unsafe { JavaVM::from_raw(vm.cast()) }));
    }
    // SAFETY: the same valid `JavaVM*`, forwarded as `rune::android_main!` does.
    unsafe { rune::__android::jni_on_load(vm, start) }
}
