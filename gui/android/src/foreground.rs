use crate::back;
use anyhow::Result;
use bkpr_android_host::{Bridge, DeviceKeys, FileEvent, Files, PickedFile, Push};
use bkpr_foreground_runtime::{
    AttachmentExport as _, EndpointRequest, PaneBrowser, SavedHost, bind_appearance,
};
use bkpr_mobile_preview::{ForegroundPane, TerminalFont};
use slint::ComponentHandle as _;
use slint::android::{
    AndroidApp,
    android_activity::{
        ConfigurationRef, MainEvent, PollEvent,
        ndk::configuration::{Keyboard, KeysHidden},
    },
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

fn bind_push(bridge: &Bridge, view: &ForegroundPane, browser: &Rc<PaneBrowser>) {
    let weak = view.as_weak();
    let pending = Arc::new(AtomicBool::new(false));
    let platform = Push::new(bridge, move || {
        if pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let queued = pending.clone();
        if weak
            .upgrade_in_event_loop(move |view| {
                queued.store(false, Ordering::Release);
                view.invoke_push_platform_changed();
            })
            .is_err()
        {
            pending.store(false, Ordering::Release);
        }
    });
    let Ok(platform) = platform else {
        view.set_push_supported(true);
        view.set_push_status("Android UnifiedPush connector unavailable.".into());
        return;
    };
    let listing = platform.clone();
    view.on_open_distributor_listing(move || {
        let _ = listing.open_distributor_listing();
    });
    browser.configure_push(platform);
}

/// Serve attachments and the download folder from the Activity's document pickers.
fn bind_files(
    bridge: &Bridge,
    view: &ForegroundPane,
    browser: &Rc<PaneBrowser>,
    private: PathBuf,
) -> Result<Files> {
    let weak = view.as_weak();
    let files = Files::new(bridge, move |event| {
        let _ = weak.upgrade_in_event_loop(move |view| match event {
            FileEvent::DownloadFolder(label) => view.set_download_folder(label.into()),
            FileEvent::Picked { request, file } => {
                let ((path, name, mime), error) = match file {
                    Ok(file) => (
                        file.map(PickedFile::keep).unwrap_or_default(),
                        String::new(),
                    ),
                    Err(error) => (Default::default(), error),
                };
                view.invoke_attachment_picked(
                    path.to_string_lossy().as_ref().into(),
                    name.into(),
                    mime.into(),
                    error.into(),
                    request as i32,
                );
            }
        });
    })?;
    view.set_download_settings(true);
    view.set_system_downloads(files.system_downloads());
    let settings = files.clone();
    view.on_configure_downloads(move |use_default| settings.configure_downloads(use_default));
    let export = files.clone();
    browser.configure_attachment_export_with_observer(
        private,
        move |transfer, attachment| export.save(transfer, attachment),
        files.clone(),
    );
    let picker = files.clone();
    browser.configure_attachment_picker(move |request| picker.pick(request.into()));
    Ok(files)
}

enum KeyAction {
    Load,
    Create,
    Forget,
}

fn update_key(keys: &DeviceKeys, action: KeyAction) -> Result<Option<(String, String)>> {
    let key = match action {
        KeyAction::Load => keys.load()?,
        KeyAction::Create => Some(keys.generate()?),
        KeyAction::Forget => {
            keys.forget()?;
            None
        }
    };
    Ok(key.map(|key| (key.fingerprint().to_owned(), key.public_line().to_owned())))
}

fn hardware_keyboard(config: &ConfigurationRef) -> bool {
    matches!(config.keyboard(), Keyboard::Qwerty) && matches!(config.keys_hidden(), KeysHidden::No)
}

struct Host {
    view: ForegroundPane,
    browser: Rc<PaneBrowser>,
    profile: SavedHost,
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
        self.browser.disconnect();
    }

    fn event(&self, event: &PollEvent<'_>) {
        let was_available = self.available();
        let suspend = match event {
            PollEvent::Main(MainEvent::Resume { .. }) => {
                self.resumed.set(true);
                false
            }
            PollEvent::Main(MainEvent::GainedFocus) => {
                self.focused.set(true);
                false
            }
            PollEvent::Main(MainEvent::LostFocus) => {
                self.focused.set(false);
                false
            }
            PollEvent::Main(MainEvent::Pause | MainEvent::Stop | MainEvent::Destroy) => {
                self.resumed.set(false);
                true
            }
            PollEvent::Main(MainEvent::InitWindow { .. }) => {
                self.surface.set(true);
                false
            }
            PollEvent::Main(MainEvent::TerminateWindow { .. }) => {
                self.surface.set(false);
                true
            }
            _ => return,
        };
        let available = self.available();
        self.browser.set_terminal_foreground(available);
        self.view.set_can_connect(available);
        if suspend {
            self.browser.background();
        } else if was_available && !available {
            self.browser.pause_focus();
        } else if !was_available && available {
            self.browser.resume_focus();
        }
    }

    fn key_action(&self, action: KeyAction) {
        if self.view.get_key_busy() || self.view.get_active() {
            return;
        }
        self.view.set_key_busy(true);
        let view = self.view.as_weak();
        let keys = self.keys.clone();
        let started = thread::Builder::new().name("bkpr-device-key".into()).spawn(move || {
            let result = update_key(&keys, action);
            let _ = view.upgrade_in_event_loop(move |view| {
                view.set_key_busy(false);
                view.set_key_error(result.is_err());
                match result {
                    Ok(Some((fingerprint, line))) => {
                        view.set_device_public_key(line.into());
                        view.set_message("".into());
                        view.set_key_fingerprint(fingerprint.into());
                    }
                    Ok(None) => {
                        view.set_device_public_key("".into());
                        view.set_key_fingerprint("".into());
                        view.set_message("Create a device key, then authorize its public key on your SSH host.".into());
                    }
                    Err(error) => {
                        view.set_device_public_key("".into());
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
}

fn install_file_glyph_fallback(view: &ForegroundPane) {
    use slint::fontique_012::{fontique::GenericFamily, shared_collection};

    let mut fonts = shared_collection();
    if let Some(icons) = fonts.family_id(&view.global::<TerminalFont>().get_family()) {
        let family = GenericFamily::SansSerif;
        let native: Vec<_> = fonts.generic_families(family).collect();
        if !native.contains(&icons) {
            fonts.set_generic_families(family, native.into_iter().chain([icons]));
        }
    }
}

pub(super) fn run(app: AndroidApp) -> Result<(), String> {
    let files = app
        .internal_data_path()
        .ok_or("Android app files unavailable")?;
    let bridge = back::bridge(&app).map_err(|error| error.to_string())?;
    let keys = DeviceKeys::new(bridge.vm().clone(), files.clone());
    let listener = Rc::new(RefCell::new(Weak::<Host>::new()));
    let configuration = app.config();
    let initial_keyboard = hardware_keyboard(&configuration);
    let events = listener.clone();
    slint::android::init_with_event_listener(app.clone(), move |event| {
        back::activity_event(event);
        if let Some(host) = events.borrow().upgrade() {
            if matches!(event, PollEvent::Main(MainEvent::ConfigChanged { .. })) {
                host.view
                    .set_hardware_keyboard(hardware_keyboard(&configuration));
            }
            host.event(event);
        }
    })
    .map_err(|error| error.to_string())?;
    let view = ForegroundPane::new().map_err(|error| error.to_string())?;
    install_file_glyph_fallback(&view);
    bind_appearance(&view, files.join("appearance.json")).map_err(|error| error.to_string())?;
    view.set_hardware_keyboard(initial_keyboard);
    let browser = PaneBrowser::bind(&view, bkpr_foreground_runtime::UsageThresholds::default())
        .map_err(|error| error.to_string())?;
    browser.configure_clipboard(bridge.clone());
    let links = bridge.clone();
    browser.configure_external_links(move |url| {
        links
            .open_link(url)
            .map_err(|error| anyhow::anyhow!("{error}"))
    });
    let attachments =
        bind_files(&bridge, &view, &browser, files.clone()).map_err(|error| error.to_string())?;
    let remote_browser = Rc::downgrade(&browser);
    let changed = Rc::downgrade(&browser);
    let profile = SavedHost::bind(
        &view,
        files.join("host-profile.json"),
        move |id| {
            if let Some(browser) = remote_browser.upgrade() {
                browser.invalidate_remote(id);
            }
        },
        move |profiles| {
            if let Some(browser) = changed.upgrade() {
                browser.replace_saved(profiles);
            }
        },
    )
    .map_err(|error| error.to_string())?;
    let endpoint = profile.endpoint_loader();
    let device_keys = keys.clone();
    browser.configure(profile.clone(), move |selected, fingerprint| {
        let (config, pin) = endpoint(selected)?;
        Ok(EndpointRequest {
            config,
            pin,
            identity: device_keys.identity(fingerprint)?,
        })
    });
    view.set_manual_connection(true);
    view.set_device_key_controls(true);
    view.set_can_connect(false);
    bind_push(&bridge, &view, &browser);
    view.set_message("".into());
    let _back = back::Binding::new(app, &view).map_err(|error| error.to_string())?;
    let host = Rc::new(Host {
        view,
        browser,
        profile,
        keys,
        resumed: Cell::new(false),
        focused: Cell::new(false),
        surface: Cell::new(false),
    });
    listener.replace(Rc::downgrade(&host));
    let weak = Rc::downgrade(&host);
    host.view.on_manage_key(move |forget| {
        if let Some(host) = weak.upgrade()
            && host.available()
        {
            if forget {
                let ready = Rc::downgrade(&host);
                if let Err(error) = host.profile.clear_preferences(&host.view, move |result| {
                    if let Some(host) = ready.upgrade() {
                        match result {
                            Ok(()) => host.key_action(KeyAction::Forget),
                            Err(error) => host.view.set_message(slint::format!(
                                "Could not clear saved preferences: {error:#}"
                            )),
                        }
                    }
                }) {
                    host.view.set_message(slint::format!(
                        "Could not clear saved preferences: {error:#}"
                    ));
                }
                return;
            }
            host.key_action(if host.view.get_key_error() {
                KeyAction::Load
            } else {
                KeyAction::Create
            });
        }
    });
    host.key_action(KeyAction::Load);
    let result = host.view.run();
    host.stop();
    attachments.close();
    result.map_err(|error| error.to_string())
}
