use crate::{attachments, back, device_key::DeviceKeys, downloads, push::PushPlatform};
use anyhow::{Context, Result, ensure};
use bkpr_foreground_runtime::{
    EndpointRequest, PaneBrowser, SavedHost, UserIdentity, bind_appearance,
};
use bkpr_foreground_runtime::{
    PushChallenge, PushDistributor, PushPlatform as RuntimePush, PushSubscription, PushTap,
};
use bkpr_mobile_preview::{ForegroundPane, TerminalFont};
use bkpr_protocol::PushRevision;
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
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

impl RuntimePush for PushPlatform {
    fn distributors(&self) -> Result<Vec<PushDistributor>> {
        Ok(PushPlatform::distributors(self)?
            .into_iter()
            .map(|d| PushDistributor {
                icon: self.distributor_icon(&d.id).ok().flatten(),
                id: d.id,
                label: d.label,
            })
            .collect())
    }

    fn notifications_allowed(&self) -> Result<bool> {
        PushPlatform::notifications_allowed(self)
    }

    fn request_permission(&self) -> Result<()> {
        PushPlatform::request_permission(self)
    }

    fn register(&self, instance: &str, distributor: &str, vapid: &str) -> Result<()> {
        PushPlatform::register(self, instance, distributor, vapid)
    }

    fn unregister(&self, instance: &str) -> Result<()> {
        PushPlatform::unregister(self, instance)
    }

    fn pending_revoke(&self, instance: &str) -> Result<Option<PushRevision>> {
        PushPlatform::pending_revoke(self, instance)
    }

    fn prepare_revoke(&self, instance: &str, revision: &PushRevision) -> Result<()> {
        PushPlatform::prepare_revoke(self, instance, revision)
    }

    fn resolve_revoke(
        &self,
        instance: &str,
        revision: &PushRevision,
        unregister: bool,
    ) -> Result<()> {
        PushPlatform::resolve_revoke(self, instance, revision, unregister)
    }

    fn registration_status(&self, instance: &str) -> Result<Option<String>> {
        PushPlatform::registration_status(self, instance)
    }

    fn endpoint(&self, instance: &str) -> Result<Option<PushSubscription>> {
        PushPlatform::endpoint(self, instance)
    }

    fn challenge(
        &self,
        instance: &str,
        destination: &str,
        generation: u64,
    ) -> Result<Option<PushChallenge>> {
        Ok(
            PushPlatform::challenge(self, instance, destination, generation)?.map(|c| {
                PushChallenge {
                    nonce: c.nonce,
                    expires_at_ms: c.expires_at_ms,
                }
            }),
        )
    }

    fn confirmed_destination(&self, instance: &str) -> Result<Option<PushRevision>> {
        PushPlatform::confirmed_destination(self, instance)
    }

    fn mark_confirmed(&self, instance: &str, proof: &PushRevision, nonce: &str) -> Result<()> {
        PushPlatform::mark_confirmed(self, instance, proof, nonce)
    }

    fn take_tap(&self) -> Result<Option<PushTap>> {
        Ok(PushPlatform::take_tap(self)?.map(|tap| PushTap {
            instance: tap.instance,
            store_id: tap.store_id,
            session_id: tap.session_id,
            notification_id: tap.notification_id,
            destination: tap.destination,
            workspace_id: tap.workspace_id,
            channel_id: tap.channel_id,
            message_id: tap.message_id,
            sequence: tap.message_sequence,
        }))
    }
}

fn bind_push(app: &AndroidApp, view: &ForegroundPane, browser: &Rc<PaneBrowser>) {
    let Ok(platform) = PushPlatform::new(app) else {
        view.set_push_supported(true);
        view.set_push_status("Android UnifiedPush connector unavailable.".into());
        return;
    };
    let listing = platform.clone();
    view.on_open_distributor_listing(move || {
        let _ = listing.open_distributor_listing();
    });
    let view = view.as_weak();
    let pending = Arc::new(AtomicBool::new(false));
    platform.on_change(move || {
        if pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let queued = pending.clone();
        if view
            .upgrade_in_event_loop(move |view| {
                queued.store(false, Ordering::Release);
                view.invoke_push_platform_changed();
            })
            .is_err()
        {
            pending.store(false, Ordering::Release);
        }
    });
    browser.configure_push(platform);
}

fn load_identity(keys: &DeviceKeys, fingerprint: &str) -> Result<UserIdentity> {
    let key = keys.load()?.context("Device key no longer enrolled")?;
    ensure!(
        key.fingerprint() == fingerprint,
        "Device identity changed; reopen the lab before connecting"
    );
    Ok(key.identity())
}

enum KeyAction {
    Load,
    Create,
    Forget,
}

fn update_key(
    keys: &DeviceKeys,
    files: &Path,
    action: KeyAction,
) -> Result<Option<(String, String)>> {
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
        Ok(Some((
            key.fingerprint().to_owned(),
            key.public_line().to_owned(),
        )))
    } else {
        if let Err(error) = fs::remove_file(exported)
            && error.kind() != ErrorKind::NotFound
        {
            return Err(error.into());
        }
        Ok(None)
    }
}

fn hardware_keyboard(config: &ConfigurationRef) -> bool {
    matches!(config.keyboard(), Keyboard::Qwerty) && matches!(config.keys_hidden(), KeysHidden::No)
}

struct Host {
    view: ForegroundPane,
    browser: Rc<PaneBrowser>,
    files: PathBuf,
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
        let files = self.files.clone();
        let keys = self.keys.clone();
        let started = thread::Builder::new().name("bkpr-device-key".into()).spawn(move || {
            let result = update_key(&keys, &files, action);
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
    let keys = DeviceKeys::new(&app).map_err(|error| error.to_string())?;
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
    browser.configure_clipboard(crate::clipboard::SystemClipboard::new(&app));
    let link_app = app.clone();
    browser.configure_external_links(move |url| {
        crate::links::open(&link_app, url).map_err(|error| anyhow::anyhow!("{error}"))
    });
    let _downloads = downloads::Binding::new(&app, &view, &browser, files.clone())
        .map_err(|error| error.to_string())?;
    let _attachments =
        attachments::Binding::new(&app, &view, &browser).map_err(|error| error.to_string())?;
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
            identity: load_identity(&device_keys, fingerprint)?,
        })
    });
    view.set_manual_connection(true);
    view.set_device_key_controls(true);
    view.set_can_connect(false);
    bind_push(&app, &view, &browser);
    view.set_message("".into());
    let _back = back::Binding::new(app, &view).map_err(|error| error.to_string())?;
    let host = Rc::new(Host {
        view,
        browser,
        files,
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
    result.map_err(|error| error.to_string())
}
