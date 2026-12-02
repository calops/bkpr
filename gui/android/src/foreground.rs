use crate::device_key::DeviceKeys;
use anyhow::{Context, Result, ensure};
use bkpr_foreground_runtime::{ForegroundRuntime, PaneRequest};
use bkpr_mobile_preview::ForegroundPane;
use serde::Deserialize;
use slint::ComponentHandle as _;
use slint::android::{
    AndroidApp,
    android_activity::{MainEvent, PollEvent},
};
use std::{
    cell::{Cell, RefCell},
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    thread,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    session: String,
    pane_id: String,
}

fn load_profile(files: &Path, keys: &DeviceKeys, fingerprint: &str) -> Result<PaneRequest> {
    let target: Target = serde_json::from_reader(
        File::open(files.join("target.json")).context("No private lab target configured")?,
    )
    .context("Invalid lab target")?;
    let config = serde_json::from_reader(
        File::open(files.join("config.json")).context("No private SSH endpoint configured")?,
    )
    .context("Invalid SSH endpoint configuration")?;
    let key = keys.load()?.context("Device key no longer enrolled")?;
    ensure!(
        key.fingerprint() == fingerprint,
        "Device identity changed; reopen the lab before connecting"
    );
    Ok(PaneRequest {
        config,
        pin: files.join("host.pub"),
        identity: key.identity(),
        session: target.session,
        pane: target.pane_id,
    })
}

enum KeyAction {
    Load,
    Create,
    Forget,
}

fn update_key(keys: &DeviceKeys, files: &Path, action: KeyAction) -> Result<Option<String>> {
    let key = match action {
        KeyAction::Load => keys.load()?,
        KeyAction::Create => Some(keys.generate()?),
        KeyAction::Forget => {
            keys.forget()?;
            None
        }
    };
    let exported = files.join("device.pub");
    if let Some(key) = key {
        let temporary = files.join("device.pub.new");
        fs::write(&temporary, key.public_line()).context("Could not export device public key")?;
        fs::rename(temporary, exported).context("Could not publish device public key")?;
        Ok(Some(key.fingerprint().to_owned()))
    } else {
        if let Err(error) = fs::remove_file(exported)
            && error.kind() != ErrorKind::NotFound
        {
            return Err(error.into());
        }
        Ok(None)
    }
}

struct Host {
    view: ForegroundPane,
    observer: RefCell<ForegroundRuntime>,
    files: PathBuf,
    keys: DeviceKeys,
    resumed: Cell<bool>,
    focused: Cell<bool>,
    surface: Cell<bool>,
}

impl Host {
    fn available(&self) -> bool {
        self.resumed.get() && self.focused.get() && self.surface.get()
    }

    fn stop(&self) {
        self.observer.borrow_mut().pause();
        self.view.set_active(false);
        self.view.set_message("Disconnected".into());
    }

    fn event(&self, event: &PollEvent<'_>) {
        match event {
            PollEvent::Main(MainEvent::Resume { .. }) => self.resumed.set(true),
            PollEvent::Main(MainEvent::GainedFocus) => self.focused.set(true),
            PollEvent::Main(MainEvent::LostFocus) => self.focused.set(false),
            PollEvent::Main(MainEvent::Pause | MainEvent::Stop | MainEvent::Destroy) => {
                self.resumed.set(false)
            }
            PollEvent::Main(MainEvent::InitWindow { .. }) => self.surface.set(true),
            PollEvent::Main(MainEvent::TerminateWindow { .. }) => self.surface.set(false),
            _ => return,
        }
        self.view.set_can_connect(self.available());
        if !self.available() && self.view.get_active() {
            self.stop();
        }
    }

    fn key_action(&self, action: KeyAction) {
        if self.view.get_key_busy() || self.view.get_active() {
            return;
        }
        self.view.set_key_busy(true);
        let view = self.view.as_weak();
        let files = self.files.clone();
        let keys = self.keys.clone();
        let started = thread::Builder::new().name("bkpr-device-key".into()).spawn(move || {
            let result = update_key(&keys, &files, action);
            let _ = view.upgrade_in_event_loop(move |view| {
                view.set_key_busy(false);
                view.set_key_error(result.is_err());
                match result {
                    Ok(Some(fingerprint)) => {
                        view.set_message(slint::format!("Read-only foreground pane\nDevice key: {fingerprint}"));
                        view.set_key_fingerprint(fingerprint.into());
                    }
                    Ok(None) => {
                        view.set_key_fingerprint("".into());
                        view.set_message("Create a device key to identify this installation to the fixture host.".into());
                    }
                    Err(error) => {
                        view.set_key_fingerprint("".into());
                        view.set_message(slint::format!("Device key unavailable: {error:#}"));
                    }
                }
            });
        });
        if let Err(error) = started {
            self.view.set_key_busy(false);
            self.view.set_key_error(true);
            self.view
                .set_message(slint::format!("Could not open device key: {error}"));
        }
    }

    fn toggle(&self) {
        if self.view.get_active() {
            self.stop();
            return;
        }
        if !self.available() {
            return;
        }
        let weak = self.view.as_weak();
        let files = self.files.clone();
        let keys = self.keys.clone();
        let fingerprint = self.view.get_key_fingerprint().to_string();
        self.view.set_message("Connecting to pane…".into());
        self.view.set_active(true);
        let result = self.observer.borrow_mut().attach(
            move || load_profile(&files, &keys, &fingerprint),
            move |result| {
                if let Some(view) = weak.upgrade() {
                    view.set_active(false);
                    view.set_message(match result {
                        Ok(()) => "Pane closed".into(),
                        Err(error) => slint::format!("Connection ended: {error:#}"),
                    });
                }
            },
        );
        if let Err(error) = result {
            self.view.set_active(false);
            self.view
                .set_message(slint::format!("Could not connect: {error:#}"));
        }
    }
}

pub(super) fn run(app: AndroidApp) -> Result<(), String> {
    let files = app
        .internal_data_path()
        .ok_or("Android app files unavailable")?;
    let keys = DeviceKeys::new(&app).map_err(|error| error.to_string())?;
    let listener = Rc::new(RefCell::new(Weak::<Host>::new()));
    let events = listener.clone();
    slint::android::init_with_event_listener(app, move |event| {
        if let Some(host) = events.borrow().upgrade() {
            host.event(event);
        }
    })
    .map_err(|error| error.to_string())?;
    let view = ForegroundPane::new().map_err(|error| error.to_string())?;
    let observer = ForegroundRuntime::new(&view).map_err(|error| error.to_string())?;
    view.set_manual_connection(true);
    view.set_can_connect(false);
    view.set_message("Read-only foreground pane".into());
    let host = Rc::new(Host {
        view,
        observer: RefCell::new(observer),
        files,
        keys,
        resumed: Cell::new(false),
        focused: Cell::new(false),
        surface: Cell::new(false),
    });
    listener.replace(Rc::downgrade(&host));
    let weak = Rc::downgrade(&host);
    host.view.on_toggle_connection(move || {
        if let Some(host) = weak.upgrade() {
            host.toggle();
        }
    });
    let weak = Rc::downgrade(&host);
    host.view.on_manage_key(move |forget| {
        if let Some(host) = weak.upgrade()
            && host.available()
        {
            host.key_action(if forget {
                KeyAction::Forget
            } else if host.view.get_key_error() {
                KeyAction::Load
            } else {
                KeyAction::Create
            });
        }
    });
    host.key_action(KeyAction::Load);
    let result = host.view.run();
    host.stop();
    result.map_err(|error| error.to_string())
}
