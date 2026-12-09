use super::{Catalog, Page, PaneBrowser, rows};
use crate::{
    AuthorityChanged, CatalogTask, EndpointRequest, SavedHost, SavedProfile, SessionEntry, Worker,
    read_sessions,
};
use anyhow::{Context, Result};
use bkpr_foreground_transport::{
    ObservedHostKey, SessionListFailed, SshPasswordAvailable, UserIdentity, discover_host_key,
    enroll_ssh_key,
};
use bkpr_mobile_preview::{RemoteConnection, RemoteConnectionStatus};
use slint::{SharedString, Timer, TimerMode};
use std::{collections::HashMap, rc::Rc, sync::Arc, time::Duration};

const RETRY_SECONDS: [u64; 5] = [1, 2, 4, 8, 16];

pub(super) type LoadEndpoint = dyn Fn(SavedProfile, &str) -> Result<EndpointRequest> + Send + Sync;
type DiscoveryResult = Result<(Arc<EndpointRequest>, Vec<SessionEntry>)>;

struct Binding {
    saved: SavedHost,
    load: Arc<LoadEndpoint>,
}

struct Discovery {
    _task: CatalogTask,
    _worker: Worker,
}

struct Verification {
    profile: SavedProfile,
    credential: String,
    stage: VerificationStage,
}

enum VerificationStage {
    Probing(u64, Option<Discovery>),
    Awaiting(ObservedHostKey),
}

struct PasswordAttempt {
    password: String,
    install_key: bool,
}

// Attempt zero is immediate. Later attempts use the numbered backoff slots.
#[derive(Clone, Copy)]
struct Attempt {
    retry: usize,
    generation: u64,
    password: bool,
}

enum Phase {
    Pending(usize),
    Waiting { attempt: Attempt, _timer: Timer },
    Discovering(Attempt, Option<Discovery>),
    Connected,
    Failed,
}

struct Connection {
    phase: Phase,
    message: SharedString,
    password_available: bool,
}

impl Connection {
    fn ready() -> Self {
        Self {
            phase: Phase::Pending(0),
            message: "".into(),
            password_available: false,
        }
    }

    fn failure(retry: usize, message: SharedString, terminal: bool) -> Self {
        let phase = if terminal || retry == RETRY_SECONDS.len() {
            Phase::Failed
        } else {
            Phase::Pending(retry + 1)
        };
        Self {
            phase,
            message,
            password_available: false,
        }
    }

    fn pause(&mut self) {
        match self.phase {
            Phase::Waiting { attempt, .. } => self.phase = Phase::Pending(attempt.retry),
            Phase::Discovering(attempt, _) => {
                *self = Self::failure(
                    attempt.retry,
                    "Connection attempt interrupted".into(),
                    attempt.password,
                );
            }
            _ => (),
        }
    }

    fn row(&self, id: &str, foreground: bool) -> RemoteConnection {
        use RemoteConnectionStatus::{Connected, Connecting, Error, Retrying};
        let (status, message) = match &self.phase {
            Phase::Pending(_) if !foreground => (Connecting, "Waiting for foreground".into()),
            Phase::Discovering(Attempt { password: true, .. }, _) => {
                (Connecting, "Signing in to SSH…".into())
            }
            Phase::Pending(0) | Phase::Discovering(Attempt { retry: 0, .. }, _) => {
                (Connecting, "Reading sessions…".into())
            }
            Phase::Pending(retry)
            | Phase::Waiting {
                attempt: Attempt { retry, .. },
                ..
            } => (
                Retrying,
                slint::format!(
                    "{} · Retrying in {}s",
                    self.message,
                    RETRY_SECONDS[retry - 1]
                ),
            ),
            Phase::Discovering(Attempt { retry, .. }, _) => (
                Retrying,
                slint::format!("Retry {retry} of {}…", RETRY_SECONDS.len()),
            ),
            Phase::Connected => (Connected, self.message.clone()),
            Phase::Failed => (Error, self.message.clone()),
        };
        RemoteConnection {
            id: id.into(),
            enabled: true,
            status,
            busy: matches!(self.phase, Phase::Discovering(..)),
            message,
        }
    }
}

#[derive(Default)]
pub(super) struct Connections {
    binding: Option<Binding>,
    saved: Vec<SavedProfile>,
    profiles_loaded: bool,
    credential: Option<String>,
    enabled: HashMap<SharedString, Connection>,
    disabling: HashMap<SharedString, u64>,
    foreground: bool,
    generation: u64,
    verification: Option<Verification>,
    verification_errors: HashMap<SharedString, SharedString>,
    password_prompt: Option<SavedProfile>,
}

impl Connections {
    pub(super) fn notification_targets(&self) -> Option<Vec<super::push::Target>> {
        let credential = self.credential.as_ref()?;
        let binding = self.binding.as_ref()?;
        self.profiles_loaded.then(|| {
            self.saved
                .iter()
                .filter(|saved| !saved.profile().pin_line().is_empty())
                .map(|saved| {
                    super::push::Target::new(
                        saved.clone(),
                        credential.clone(),
                        binding.load.clone(),
                    )
                })
                .collect()
        })
    }

    pub(super) fn notification_visit_picks(&mut self, host: &str) -> Option<&[String]> {
        self.enabled.get_mut(host)?.phase = Phase::Connected;
        Some(self.picks(host))
    }

    fn saved(&self, id: &str) -> Option<&SavedProfile> {
        self.saved.iter().find(|saved| saved.id() == id)
    }

    pub(super) fn picks(&self, host: &str) -> &[String] {
        self.saved(host)
            .zip(self.credential.as_deref())
            .and_then(|(saved, credential)| saved.preferences(credential))
            .map_or(&[], |preferences| preferences.sessions())
    }
}

impl PaneBrowser {
    pub(super) fn bind_connections(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_toggle_connection(move |id, enabled| {
            if let Some(owner) = weak.upgrade() {
                owner.set_enabled(&id, enabled);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_retry_connection(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.retry_connection(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_resolve_host_verification(move |id, trust| {
            if let Some(owner) = weak.upgrade() {
                owner.resolve_host_verification(&id, trust);
            }
        });
        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_submit_password_enrollment(move |id, password, install_key| {
                if let Some(owner) = weak.upgrade() {
                    owner.submit_password(&id, password.as_str(), install_key);
                }
            });
        let weak = Rc::downgrade(owner);
        owner.view.on_cancel_password_enrollment(move |id| {
            if let Some(owner) = weak.upgrade() {
                owner.dismiss_password_prompt(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_identity_changed(move |fingerprint| {
            if let Some(owner) = weak.upgrade() {
                owner.set_identity((!fingerprint.is_empty()).then(|| fingerprint.to_string()));
            }
        });
    }

    /// Supply the private settings owner and a worker-side endpoint loader. Each
    /// attempt passes the exact saved enrollment and expected SSH fingerprint.
    /// A loader must not offer a credential or connect to a different enrollment.
    pub fn configure(
        self: &Rc<Self>,
        saved: SavedHost,
        load: impl Fn(SavedProfile, &str) -> Result<EndpointRequest> + Send + Sync + 'static,
    ) {
        self.connections.borrow_mut().binding = Some(Binding {
            saved,
            load: Arc::new(load),
        });
        self.start_pending();
    }

    /// Apply a committed settings snapshot from the storage worker. A changed
    /// enrollment cannot inherit the old enrollment's visits or retries.
    pub fn replace_saved(self: &Rc<Self>, profiles: &[SavedProfile]) {
        let invalidated = {
            let connections = self.connections.borrow();
            connections
                .saved
                .iter()
                .filter(|old| !profiles.iter().any(|saved| old.same_enrollment(saved)))
                .map(|saved| SharedString::from(saved.id()))
                .collect::<Vec<_>>()
        };
        for host in invalidated {
            self.invalidate_remote(&host);
        }
        {
            let mut connections = self.connections.borrow_mut();
            connections.saved = profiles.to_vec();
            connections.profiles_loaded = true;
        }
        self.publish_push_profiles();
        self.reconcile_connections();
    }

    /// Revoke the exact visit and cancel its retry before editing or removing
    /// its saved authority. Wait for a new committed snapshot before using it.
    pub fn invalidate_remote(&self, host: &str) {
        if self
            .connections
            .borrow()
            .verification
            .as_ref()
            .is_some_and(|verification| verification.profile.id() == host)
        {
            self.cancel_host_verification();
        }
        {
            self.invalidate_push_host(host);
            let mut connections = self.connections.borrow_mut();
            connections.saved.retain(|saved| saved.id() != host);
            connections.enabled.remove(host);
            connections.disabling.remove(host);
            connections.verification_errors.remove(host);
            if connections
                .password_prompt
                .as_ref()
                .is_some_and(|profile| profile.id() == host)
            {
                connections.password_prompt = None;
            }
        }
        if !self.retire_remote(host) {
            self.publish_connections();
        }
    }

    /// Record the current independently loaded device credential, or None while
    /// no usable device credential is available. Never adopt another key's picks.
    pub fn set_identity(self: &Rc<Self>, credential: Option<String>) {
        let retired = {
            let mut connections = self.connections.borrow_mut();
            if connections.credential == credential {
                return;
            }
            let retired = connections.notification_targets().unwrap_or_default();
            connections.credential = credential;
            connections.enabled.clear();
            connections.disabling.clear();
            connections.password_prompt = None;
            retired
        };
        self.cancel_host_verification();
        self.invalidate_push_identity(retired);
        let hosts: Vec<_> = self
            .remotes
            .borrow()
            .connected
            .iter()
            .map(|catalog| catalog.row.id.clone())
            .collect();
        for host in hosts {
            self.retire_remote(&host);
        }
        self.reconcile_connections();
        self.push_platform_changed();
    }

    fn reconcile_connections(self: &Rc<Self>) {
        let removed = {
            let mut connections = self.connections.borrow_mut();
            let Connections {
                saved,
                credential,
                enabled,
                disabling,
                ..
            } = &mut *connections;
            let mut removed = Vec::new();
            enabled.retain(|host, _| {
                let keep = !disabling.contains_key(host)
                    && credential.as_deref().is_some_and(|credential| {
                        saved.iter().any(|saved| {
                            saved.id() == host.as_str()
                                && saved.preferences(credential).is_some_and(|p| p.enabled())
                        })
                    });
                if !keep {
                    removed.push(host.clone());
                }
                keep
            });
            if let Some(credential) = credential.as_deref() {
                for saved in saved {
                    if saved.preferences(credential).is_some_and(|p| p.enabled())
                        && !disabling.contains_key(saved.id())
                        && !enabled.contains_key(saved.id())
                    {
                        enabled.insert(saved.id().into(), Connection::ready());
                    }
                }
            }
            removed
        };
        for host in removed {
            self.retire_remote(&host);
        }
        {
            let connections = self.connections.borrow();
            for catalog in &mut self.remotes.borrow_mut().connected {
                if catalog.notification_only {
                    continue;
                }
                catalog.apply_picks(connections.picks(&catalog.row.id));
            }
        }
        self.start_pending();
    }

    fn set_enabled(self: &Rc<Self>, host: &str, enabled: bool) {
        if self.page.get() != Page::Manage || !self.discovery_available() {
            return;
        }
        if enabled
            && self
                .connections
                .borrow()
                .saved(host)
                .is_some_and(|saved| saved.profile().pin_line().is_empty())
        {
            self.probe_host_key(host);
            return;
        }
        let Some((store, credential)) = self.settings(host) else {
            return;
        };
        self.view.set_profile_error("".into());
        let disable = (!enabled).then(|| self.fence_disabled(host));
        let weak = Rc::downgrade(self);
        let id = SharedString::from(host);
        let started = store.set_enabled(&self.view, host, &credential, enabled, move |result| {
            let Some(owner) = weak.upgrade() else {
                return;
            };
            if let Some(generation) = disable {
                owner.complete_disable(&id, generation, result);
            } else if let Err(error) = result {
                owner.report_settings_error(error);
            }
        });
        if let Err(error) = started {
            if let Some(generation) = disable {
                self.complete_disable(host, generation, Err(error));
            } else {
                self.report_settings_error(error);
            }
        }
    }

    fn probe_host_key(self: &Rc<Self>, host: &str) {
        let (generation, address) = {
            let mut connections = self.connections.borrow_mut();
            if connections.verification.is_some() {
                return;
            }
            let Some((profile, credential)) = connections
                .saved(host)
                .cloned()
                .zip(connections.credential.clone())
            else {
                return;
            };
            connections.verification_errors.remove(host);
            connections.generation += 1;
            let generation = connections.generation;
            let address = profile.profile().address().clone();
            connections.verification = Some(Verification {
                profile,
                credential,
                stage: VerificationStage::Probing(generation, None),
            });
            (generation, address)
        };
        self.view.set_profile_error("".into());
        let weak = Rc::downgrade(self);
        match Worker::new().and_then(|worker| {
            let task = worker.lookup(
                move || async move { discover_host_key(&address).await },
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        owner.complete_host_probe(generation, result);
                    }
                },
            )?;
            Ok(Discovery {
                _task: task,
                _worker: worker,
            })
        }) {
            Ok(work) => {
                if let Some(Verification {
                    stage: VerificationStage::Probing(_, task),
                    ..
                }) = &mut self.connections.borrow_mut().verification
                {
                    *task = Some(work);
                }
                self.publish_connections();
            }
            Err(error) => self.complete_host_probe(generation, Err(error)),
        }
    }

    fn complete_host_probe(&self, generation: u64, result: Result<ObservedHostKey>) {
        let mut connections = self.connections.borrow_mut();
        let Some(verification) = connections.verification.as_mut().filter(|verification| {
            matches!(verification.stage, VerificationStage::Probing(current, _) if current == generation)
        }) else {
            return;
        };
        match result {
            Ok(key) => verification.stage = VerificationStage::Awaiting(key),
            Err(error) => {
                let host = verification.profile.id().into();
                connections.verification = None;
                connections.verification_errors.insert(host, slint::format!("{error:#}"));
            }
        }
        drop(connections);
        self.publish_connections();
    }

    pub(super) fn cancel_host_verification(&self) {
        let verification = self.connections.borrow_mut().verification.take();
        if verification.is_some() {
            drop(verification);
            self.publish_connections();
        }
    }

    fn resolve_host_verification(self: &Rc<Self>, host: &str, trust: bool) {
        if self.page.get() != Page::Manage
            || !self.discovery_available()
            || self.view.get_profile_open()
            || self.view.get_profile_busy()
        {
            return;
        }
        let (store, verification) = {
            let mut connections = self.connections.borrow_mut();
            let Some(verification) = connections.verification.as_ref() else {
                return;
            };
            if verification.profile.id() != host
                || !matches!(verification.stage, VerificationStage::Awaiting(_))
                || connections.credential.as_deref() != Some(verification.credential.as_str())
                || !connections
                    .saved(host)
                    .is_some_and(|saved| saved.same_enrollment(&verification.profile))
            {
                return;
            }
            let Some(store) = connections
                .binding
                .as_ref()
                .map(|binding| binding.saved.clone())
            else {
                return;
            };
            let Some(verification) = connections.verification.take() else {
                return;
            };
            (store, verification)
        };
        self.publish_connections();
        if trust && let VerificationStage::Awaiting(key) = verification.stage {
            let weak = Rc::downgrade(self);
            let started = store.trust_and_enable(
                verification.profile,
                key.pin_line,
                verification.credential,
                move |result| {
                    if let Err(error) = result
                        && let Some(owner) = weak.upgrade()
                    {
                        owner.report_settings_error(error);
                    }
                },
            );
            if let Err(error) = started {
                self.report_settings_error(error);
            }
        }
    }

    fn fence_disabled(&self, host: &str) -> u64 {
        let generation = {
            let mut connections = self.connections.borrow_mut();
            connections.generation += 1;
            let generation = connections.generation;
            connections.disabling.insert(host.into(), generation);
            connections.enabled.remove(host);
            generation
        };
        if !self.retire_remote(host) {
            self.publish_connections();
        }
        generation
    }

    fn complete_disable(self: &Rc<Self>, host: &str, generation: u64, result: Result<()>) {
        {
            let mut connections = self.connections.borrow_mut();
            if connections.disabling.get(host) != Some(&generation) {
                return;
            }
            connections.disabling.remove(host);
            if let Err(error) = result {
                connections.enabled.insert(
                    host.into(),
                    Connection::failure(
                        0,
                        slint::format!("Could not turn this remote off: {error:#}"),
                        true,
                    ),
                );
            }
        }
        self.reconcile_connections();
    }

    pub(super) fn toggle_session(self: &Rc<Self>, host: &str, id: &str, shown: bool) {
        if self.page.get() != Page::Manage || !self.discovery_available() {
            return;
        }
        let valid = self.remotes.borrow().get(host).is_some_and(|catalog| {
            catalog.session_index(id).is_some() && catalog.attached_session(id).is_some() != shown
        });
        if !valid {
            return;
        }
        if let Some((store, credential)) = self.settings(host) {
            self.view.set_profile_error("".into());
            let weak = Rc::downgrade(self);
            let started =
                store.set_session(&self.view, host, &credential, id, shown, move |result| {
                    if let Err(error) = result
                        && let Some(owner) = weak.upgrade()
                    {
                        owner.report_settings_error(error);
                    }
                });
            if let Err(error) = started {
                self.report_settings_error(error);
            }
        }
    }

    fn report_settings_error(&self, error: anyhow::Error) {
        self.view
            .set_profile_error(slint::format!("Host settings: {error:#}"));
    }

    fn settings(&self, host: &str) -> Option<(SavedHost, String)> {
        let c = self.connections.borrow();
        c.saved(host)?;
        (!c.disabling.contains_key(host)).then_some(())?;
        Some((c.binding.as_ref()?.saved.clone(), c.credential.clone()?))
    }

    fn retry_connection(self: &Rc<Self>, host: &str) {
        if self.page.get() != Page::Manage || !self.discovery_available() {
            return;
        }
        if self.connections.borrow().verification_errors.contains_key(host) {
            self.set_enabled(host, true);
            return;
        }
        {
            let mut c = self.connections.borrow_mut();
            let Some(connection) = c.enabled.get_mut(host) else {
                return;
            };
            if !matches!(connection.phase, Phase::Failed) {
                return;
            }
            *connection = Connection::ready();
        }
        self.start_pending();
    }

    pub(super) fn prompt_for_pending_password(&self) {
        let host = {
            let connections = self.connections.borrow();
            let mut candidates = connections.saved.iter().filter(|saved| {
                connections
                    .enabled
                    .get(saved.id())
                    .is_some_and(|connection| {
                        matches!(connection.phase, Phase::Failed) && connection.password_available
                    })
            });
            let first = candidates.next();
            first
                .filter(|_| candidates.next().is_none())
                .map(|saved| saved.id().to_owned())
        };
        if let Some(host) = host {
            self.open_password_prompt(&host);
        }
    }

    fn open_password_prompt(&self, host: &str) {
        if self.page.get() != Page::Manage
            || !self.discovery_available()
            || self.view.get_profile_open()
            || self.view.get_profile_busy()
        {
            return;
        }
        let mut connections = self.connections.borrow_mut();
        if connections.password_prompt.is_some()
            || connections.verification.is_some()
            || !connections.enabled.get(host).is_some_and(|connection| {
                matches!(connection.phase, Phase::Failed) && connection.password_available
            })
        {
            return;
        }
        connections.password_prompt = connections.saved(host).cloned();
        drop(connections);
        self.publish_connections();
    }

    fn dismiss_password_prompt(&self, host: &str) {
        let mut connections = self.connections.borrow_mut();
        if connections
            .password_prompt
            .as_ref()
            .is_none_or(|profile| profile.id() != host)
        {
            return;
        }
        connections.password_prompt = None;
        drop(connections);
        self.publish_connections();
    }

    pub(super) fn cancel_password_prompt(&self) {
        let prompt = self.connections.borrow_mut().password_prompt.take();
        if prompt.is_some() {
            self.publish_connections();
        }
    }

    fn submit_password(self: &Rc<Self>, host: &str, password: &str, install_key: bool) {
        if self.page.get() != Page::Manage
            || !self.discovery_available()
            || password.is_empty()
            || self.view.get_profile_open()
            || self.view.get_profile_busy()
        {
            return;
        }
        let attempt = {
            let mut connections = self.connections.borrow_mut();
            if !connections
                .password_prompt
                .as_ref()
                .is_some_and(|expected| {
                    expected.id() == host
                        && connections
                            .saved(host)
                            .is_some_and(|current| expected.same_enrollment(current))
                })
                || !connections.enabled.get(host).is_some_and(|connection| {
                    matches!(connection.phase, Phase::Failed) && connection.password_available
                })
            {
                return;
            }
            connections.password_prompt = None;
            connections.generation += 1;
            Attempt {
                retry: 0,
                generation: connections.generation,
                password: true,
            }
        };
        self.start_discovery(
            host.into(),
            attempt,
            Some(PasswordAttempt {
                password: password.to_owned(),
                install_key,
            }),
        );
        self.publish_connections();
    }

    pub(super) fn publish_connections(&self) {
        let c = self.connections.borrow();
        let prompt = c.password_prompt.as_ref();
        self.view
            .set_password_enrollment_endpoint(prompt.map_or_else(SharedString::default, |saved| {
                let profile = saved.profile();
                slint::format!("{}@{}", profile.username(), profile.address())
            }));
        self.view
            .set_password_enrollment_id(prompt.map_or("", SavedProfile::id).into());
        let candidate = c.verification.as_ref().and_then(|v| match &v.stage {
            VerificationStage::Awaiting(key) => Some((v.profile.profile(), v.profile.id(), key)),
            VerificationStage::Probing(..) => None,
        });
        let endpoint = candidate.map_or_else(SharedString::default, |(profile, _, _)| {
            slint::format!("{}@{}", profile.username(), profile.address())
        });
        self.view.set_host_verification_endpoint(endpoint);
        let (host, fingerprint) =
            candidate.map_or(("", ""), |(_, host, key)| (host, key.fingerprint.as_str()));
        self.view
            .set_host_verification_fingerprint(fingerprint.into());
        self.view.set_host_verification_id(host.into());
        self.view
            .set_host_connections(rows(c.saved.iter().map(|saved| {
                if c.verification.as_ref().is_some_and(|v| {
                    v.profile.id() == saved.id()
                        && matches!(v.stage, VerificationStage::Probing(..))
                }) {
                    return RemoteConnection {
                        id: saved.id().into(),
                        status: RemoteConnectionStatus::Connecting,
                        busy: true,
                        message: "Reading SSH host fingerprint…".into(),
                        ..Default::default()
                    };
                }
                if let Some(message) = c.verification_errors.get(saved.id()) {
                    return RemoteConnection {
                        id: saved.id().into(),
                        status: RemoteConnectionStatus::Error,
                        message: message.clone(),
                        ..Default::default()
                    };
                }
                c.enabled.get(saved.id()).map_or_else(
                    || RemoteConnection {
                        id: saved.id().into(),
                        ..Default::default()
                    },
                    |connection| connection.row(saved.id(), c.foreground),
                )
            })));
        self.view.set_active(
            c.enabled
                .values()
                .any(|connection| !matches!(connection.phase, Phase::Failed)),
        );
    }

    fn discovery_available(&self) -> bool {
        self.connections.borrow().foreground && self.view.get_can_connect()
    }

    pub(super) fn pause_discovery(&self) {
        let mut connections = self.connections.borrow_mut();
        connections.foreground = false;
        connections.verification = None;
        connections.password_prompt = None;
        for connection in connections.enabled.values_mut() {
            connection.pause();
        }
        drop(connections);
        self.publish_connections();
    }

    pub(super) fn resume_discovery(self: &Rc<Self>) {
        self.connections.borrow_mut().foreground = self.view.get_can_connect();
        self.start_pending();
    }

    pub(super) fn reset_discovered(&self) {
        for connection in self.connections.borrow_mut().enabled.values_mut() {
            if matches!(connection.phase, Phase::Connected) {
                *connection = Connection::ready();
            }
        }
    }

    pub(super) fn rediscover_retired_host(&self, host: &str) {
        if let Some(connection) = self.connections.borrow_mut().enabled.get_mut(host)
            && matches!(connection.phase, Phase::Connected)
        {
            *connection = Connection::ready();
        }
    }

    pub(super) fn set_session_catalog_notice(&self, host: &str, notice: SharedString) {
        let changed = self
            .connections
            .borrow_mut()
            .enabled
            .get_mut(host)
            .filter(|connection| matches!(connection.phase, Phase::Connected))
            .is_some_and(|connection| {
                if connection.message == notice {
                    return false;
                }
                connection.message = notice;
                true
            });
        if changed {
            self.publish_connections();
        }
    }

    pub(super) fn host_failed(self: &Rc<Self>, host: &str, message: SharedString, terminal: bool) {
        {
            let mut connections = self.connections.borrow_mut();
            if let Some(connection) = connections.enabled.get_mut(host) {
                *connection = Connection::failure(0, message, terminal);
            }
        }
        self.retire_remote(host);
        self.load_home_summaries();
        self.start_pending();
    }

    fn start_pending(self: &Rc<Self>) {
        if self.discovery_available() {
            let pending = {
                let connections = self.connections.borrow();
                connections.binding.as_ref().map(|_| {
                    connections
                        .enabled
                        .iter()
                        .filter_map(|(id, connection)| match connection.phase {
                            Phase::Pending(retry) => Some((id.clone(), retry)),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                })
            };
            if let Some(pending) = pending {
                for (host, retry) in pending {
                    self.schedule(host, retry);
                }
            }
        }
        self.publish_connections();
    }

    fn schedule(self: &Rc<Self>, host: SharedString, retry: usize) {
        let attempt = {
            let mut c = self.connections.borrow_mut();
            if !c.enabled.get(&host).is_some_and(|connection| {
                matches!(connection.phase, Phase::Pending(current) if current == retry)
            }) {
                return;
            }
            c.generation += 1;
            Attempt {
                retry,
                generation: c.generation,
                password: false,
            }
        };
        if retry == 0 {
            self.start_discovery(host, attempt, None);
        } else {
            let timer = Timer::default();
            let weak = Rc::downgrade(self);
            let id = host.clone();
            timer.start(
                TimerMode::SingleShot,
                Duration::from_secs(RETRY_SECONDS[retry - 1]),
                move || {
                    if let Some(owner) = weak.upgrade() {
                        owner.delay_elapsed(id.clone(), attempt);
                    }
                },
            );
            if let Some(connection) = self.connections.borrow_mut().enabled.get_mut(&host) {
                connection.phase = Phase::Waiting {
                    attempt,
                    _timer: timer,
                };
            }
        }
    }

    fn delay_elapsed(self: &Rc<Self>, host: SharedString, attempt: Attempt) {
        if self.discovery_available()
            && self
                .connections
                .borrow()
                .enabled
                .get(&host)
                .is_some_and(|connection| {
                    matches!(connection.phase, Phase::Waiting { attempt: current, .. }
                    if current.generation == attempt.generation)
                })
        {
            self.start_discovery(host, attempt, None);
            self.publish_connections();
        }
    }

    fn start_discovery(
        self: &Rc<Self>,
        host: SharedString,
        attempt: Attempt,
        password: Option<PasswordAttempt>,
    ) {
        let (load, saved, credential) = {
            let mut c = self.connections.borrow_mut();
            let Some((binding, saved)) = c.binding.as_ref().zip(c.saved(&host)) else {
                return;
            };
            let Some(credential) = c.credential.clone() else {
                return;
            };
            let endpoint = (binding.load.clone(), saved.clone(), credential);
            let Some(connection) = c.enabled.get_mut(&host) else {
                return;
            };
            connection.phase = Phase::Discovering(attempt, None);
            endpoint
        };
        let weak = Rc::downgrade(self);
        let id = host.clone();
        let started = Worker::new().and_then(|worker| {
            // Catalog work owns its cancellation and worker independently of the
            // selected pane/chat. Neither may replace the other's pending job.
            let task = worker.lookup(
                move || async move {
                    let mut endpoint =
                        tokio::task::spawn_blocking(move || load(saved, &credential))
                            .await
                            .context(AuthorityChanged("Loading the saved SSH endpoint failed"))?
                            .context(AuthorityChanged(
                                "Saved SSH endpoint or credential unavailable",
                            ))?;
                    if let Some(PasswordAttempt {
                        password,
                        install_key,
                    }) = password
                    {
                        if install_key {
                            enroll_ssh_key(
                                &endpoint.config,
                                &endpoint.pin,
                                &endpoint.identity,
                                password,
                            )
                            .await?;
                        } else {
                            endpoint.identity = UserIdentity::password_for_visit(password)?;
                        }
                    }
                    let endpoint = Arc::new(endpoint);
                    let sessions = read_sessions(&endpoint).await?;
                    Ok((endpoint, sessions))
                },
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        owner.complete_discovery(&id, attempt, result);
                    }
                },
            )?;
            Ok(Discovery {
                _task: task,
                _worker: worker,
            })
        });
        match started {
            Ok(work) => {
                let mut c = self.connections.borrow_mut();
                if let Some(Connection {
                    phase: Phase::Discovering(_, task),
                    ..
                }) = c.enabled.get_mut(&host)
                {
                    *task = Some(work);
                }
            }
            Err(error) => self.complete_discovery(&host, attempt, Err(error)),
        }
    }

    fn complete_discovery(self: &Rc<Self>, host: &str, attempt: Attempt, result: DiscoveryResult) {
        if !self.discovery_available() {
            return;
        }
        let connected = {
            let mut connections = self.connections.borrow_mut();
            let Some(connection) = connections.enabled.get_mut(host) else {
                return;
            };
            if !matches!(connection.phase, Phase::Discovering(current, _) if current.generation == attempt.generation)
            {
                return;
            }
            match result {
                Ok((endpoint, sessions)) => {
                    connection.phase = Phase::Connected;
                    connection.message = "".into();
                    connection.password_available = false;
                    self.remotes.borrow_mut().connected.push(Catalog::new(
                        host.into(),
                        endpoint,
                        sessions,
                        connections.picks(host),
                    ));
                    true
                }
                Err(error) => {
                    let password_available = error.is::<SshPasswordAvailable>();
                    let terminal = attempt.password
                        || password_available
                        || error.is::<AuthorityChanged>()
                        || error.is::<SessionListFailed>();
                    let message = if password_available {
                        error.to_string().into()
                    } else {
                        slint::format!("{error:#}")
                    };
                    *connection = Connection::failure(attempt.retry, message, terminal);
                    connection.password_available = password_available;
                    false
                }
            }
        };
        if connected {
            self.publish_remotes();
            self.load_home_summaries();
        } else {
            if !attempt.password {
                self.open_password_prompt(host);
            }
            self.start_pending();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "tests.rs"]
pub(super) mod tests;
