use super::{AuthorityChanged, Config, HostPin, HostProfile, SavedProfile};
use anyhow::{Context, Result, ensure};
use bkpr_foreground_transport::HostProfiles;
use bkpr_mobile_preview::{CatalogRoute, ForegroundPane, HostDraft, SavedRemote};
use slint::{ComponentHandle, Model, ModelRc, ModelTracker, SharedString};
use std::{
    any::Any,
    cell::RefCell,
    collections::VecDeque,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    thread,
};
use tokio::sync::mpsc;

const SETTINGS_CAPACITY: usize = 16;
type Invalidate = dyn Fn(&str);
type Changed = dyn Fn(&[SavedProfile]);
type Receipt = Box<dyn FnOnce(Result<()>)>;

/// Event-thread binding to the shared app-private remote settings worker.
#[derive(Clone)]
pub struct SavedHost(Rc<Binding>);

struct Binding {
    path: Arc<Path>,
    jobs: mpsc::Sender<Change>,
    pending: RefCell<VecDeque<Pending>>,
    invalidate: Box<Invalidate>,
    changed: Box<Changed>,
}

enum Pending {
    Editor {
        revoked: Option<String>,
        message: Option<&'static str>,
        removing: bool,
    },
    Preference(Receipt),
}

struct Completion {
    profiles: Option<HostProfiles>,
    result: Result<()>,
}

enum Editor {
    Add,
    Edit(SavedProfile),
}

enum Change {
    Load,
    Add(HostProfile),
    Edit(SavedProfile, HostProfile),
    Remove(SavedProfile),
    Enabled(SavedProfile, String, bool),
    TrustAndEnable(SavedProfile, String, String),
    Session(SavedProfile, String, String, bool),
    ClearPreferences,
}

impl Change {
    fn apply(self, path: &Path) -> Result<HostProfiles> {
        match self {
            Self::Load => HostProfiles::load(path),
            Self::Add(next) => HostProfiles::add(path, next),
            Self::Edit(expected, next) => HostProfiles::replace(path, &expected, next),
            Self::Remove(expected) => HostProfiles::remove(path, &expected),
            Self::Enabled(expected, key, enabled) => {
                HostProfiles::set_enabled(path, &expected, &key, enabled)
            }
            Self::TrustAndEnable(expected, pin, credential) => {
                HostProfiles::trust_and_enable(path, &expected, &pin, &credential)
            }
            Self::Session(expected, key, session, enabled) => {
                HostProfiles::set_session(path, &expected, &key, &session, enabled)
            }
            Self::ClearPreferences => HostProfiles::clear_preferences(path),
        }
    }

    fn invalidated(&self) -> Option<&str> {
        match self {
            Self::Edit(expected, _) | Self::Remove(expected) => Some(expected.id()),
            _ => None,
        }
    }

    fn receipt(&self) -> Option<&'static str> {
        match self {
            Self::Load
            | Self::Enabled(..)
            | Self::TrustAndEnable(..)
            | Self::Session(..)
            | Self::ClearPreferences => None,
            Self::Add(_) | Self::Edit(_, _) => Some("Remote saved. Connect when ready."),
            Self::Remove(_) => Some("Remote deleted. Your device key is unchanged."),
        }
    }
}

struct RemoteRows {
    profiles: RefCell<HostProfiles>,
    rows: Vec<SavedRemote>,
}

impl RemoteRows {
    fn project(profiles: HostProfiles) -> Self {
        let rows = profiles
            .entries()
            .iter()
            .map(|saved| SavedRemote {
                id: saved.id().into(),
                profile: draft(saved.profile()),
            })
            .collect();
        Self {
            profiles: RefCell::new(profiles),
            rows,
        }
    }
}

impl Model for RemoteRows {
    type Data = SavedRemote;

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        self.rows.get(row).cloned()
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn displayed(draft: &HostDraft) -> Result<HostProfile> {
    HostProfile::new(&draft.address, &draft.user, &draft.binary, &draft.pin)
}

fn draft(profile: &HostProfile) -> HostDraft {
    HostDraft {
        address: slint::format!("{}", profile.address()),
        user: profile.username().into(),
        binary: profile.binary().into(),
        pin: profile.pin_line().into(),
    }
}

fn shown(view: &ForegroundPane, id: &str) -> Result<SavedProfile> {
    view.get_saved_hosts()
        .as_any()
        .downcast_ref::<RemoteRows>()
        .and_then(|model| model.profiles.borrow().entry(id).cloned())
        .context("This remote is no longer saved")
}

fn can_edit(view: &ForegroundPane) -> bool {
    view.get_can_connect()
        && !view.get_profile_busy()
        && !view.get_profile_open()
        && view.get_route() == CatalogRoute::Manage
}

fn show_error(view: &ForegroundPane, error: anyhow::Error) {
    view.set_profile_error(slint::format!("Host settings: {error:#}"));
}

impl SavedHost {
    /// A binding whose changes go nowhere.
    #[cfg(test)]
    pub(crate) fn idle() -> Self {
        Self(Rc::new(Binding {
            path: Path::new("unused").into(),
            jobs: mpsc::channel(1).0,
            pending: RefCell::new(VecDeque::new()),
            invalidate: Box::new(|_| {}),
            changed: Box::new(|_| {}),
        }))
    }

    /// Bind one window to a file in a caller-owned private directory. Confirmed edits
    /// revoke the exact remote before publication. `on_changed` receives the initial
    /// load and subsequent snapshots on the event thread, before operation receipts.
    pub fn bind(
        view: &ForegroundPane,
        path: PathBuf,
        on_invalidated: impl Fn(&str) + 'static,
        on_changed: impl Fn(&[SavedProfile]) + 'static,
    ) -> Result<Self> {
        let (jobs, mut queued) = mpsc::channel::<Change>(SETTINGS_CAPACITY);
        let (results, mut completed) = mpsc::channel(SETTINGS_CAPACITY);
        let path: Arc<Path> = path.into();
        let owner = Self(Rc::new(Binding {
            path: path.clone(),
            jobs,
            pending: RefCell::new(VecDeque::new()),
            invalidate: Box::new(on_invalidated),
            changed: Box::new(on_changed),
        }));
        let weak = view.as_weak();
        let binding = Rc::downgrade(&owner.0);
        let waiting = slint::spawn_local(async move {
            while let Some(completion) = completed.recv().await {
                let Some((view, binding)) = weak.upgrade().zip(binding.upgrade()) else {
                    return;
                };
                SavedHost(binding).complete(&view, completion);
            }
            if let Some((view, binding)) = weak.upgrade().zip(binding.upgrade()) {
                let owner = SavedHost(binding);
                while !owner.0.pending.borrow().is_empty() {
                    owner.complete(
                        &view,
                        Completion {
                            profiles: None,
                            result: Err(anyhow::anyhow!("host settings worker stopped")),
                        },
                    );
                }
            }
        })?;
        if let Err(error) = thread::Builder::new()
            .name("bkpr-host-settings".into())
            .spawn(move || {
                while let Some(change) = queued.blocking_recv() {
                    let editor_mutation = change.receipt().is_some();
                    let completion = match change.apply(&path) {
                        Ok(profiles) => Completion {
                            profiles: Some(profiles),
                            result: Ok(()),
                        },
                        Err(error) => Completion {
                            // A lost editor CAS may mean a different endpoint is on disk.
                            profiles: editor_mutation
                                .then(|| HostProfiles::load(&path).ok())
                                .flatten(),
                            result: Err(error),
                        },
                    };
                    // Finish admitted writes even after the UI stops receiving receipts.
                    let _ = results.blocking_send(completion);
                }
            })
        {
            waiting.abort();
            return Err(error).context("starting host settings worker");
        }
        let editor = Rc::new(RefCell::new(None));
        let (weak, editing) = (view.as_weak(), editor.clone());
        view.on_edit_remote(move |id| {
            let Some(view) = weak.upgrade().filter(can_edit) else {
                return;
            };
            let (edit, initial) = if id.is_empty() {
                (Editor::Add, HostDraft::default())
            } else {
                match shown(&view, &id) {
                    Ok(saved) => {
                        let initial = draft(saved.profile());
                        (Editor::Edit(saved), initial)
                    }
                    Err(error) => return show_error(&view, error),
                }
            };
            editing.replace(Some(edit));
            view.set_profile_initial(initial);
            view.set_profile_error(SharedString::default());
            view.set_profile_open(true);
        });
        let (weak, editing) = (view.as_weak(), editor.clone());
        view.on_cancel_profile(move || {
            if let Some(view) = weak.upgrade()
                && view.get_profile_open()
                && !view.get_profile_busy()
            {
                editing.take();
                view.set_profile_error(SharedString::default());
                view.set_profile_open(false);
            }
        });
        let (weak, store) = (view.as_weak(), owner.clone());
        view.on_save_profile(move |value| {
            let Some(view) = weak.upgrade().filter(|view| {
                view.get_profile_open() && view.get_can_connect() && !view.get_profile_busy()
            }) else {
                return;
            };
            let next = match displayed(&value) {
                Ok(next) => next,
                Err(error) => return show_error(&view, error),
            };
            let change = match editor.take() {
                Some(Editor::Add) => Change::Add(next),
                Some(Editor::Edit(expected)) => Change::Edit(expected, next),
                None => return,
            };
            store.run_editor(&view, change);
        });
        let (weak, store) = (view.as_weak(), owner.clone());
        view.on_remove_remote(move |id| {
            let Some(view) = weak.upgrade().filter(can_edit) else {
                return;
            };
            match shown(&view, &id) {
                Ok(expected) => store.run_editor(&view, Change::Remove(expected)),
                Err(error) => show_error(&view, error),
            }
        });
        owner.run_editor(view, Change::Load);
        Ok(owner)
    }

    /// Capture the exact revision associated with the displayed remote ID, without I/O.
    pub fn selection(view: &ForegroundPane, id: &str) -> Result<SavedProfile> {
        ensure!(
            !view.get_profile_busy() && !view.get_profile_open(),
            "Finish editing remotes before connecting"
        );
        shown(view, id)
    }

    /// Build a sendable disk validator for connection workers. It rejects a removed
    /// or replaced trust snapshot before opening a socket; preferences do not fence it.
    pub fn endpoint_loader(
        &self,
    ) -> impl Fn(SavedProfile) -> Result<(Config, HostPin)> + Clone + Send + Sync + 'static {
        let path = self.0.path.clone();
        move |selected| {
            ensure!(
                HostProfiles::load(&path)?
                    .entry(selected.id())
                    .is_some_and(|current| current.same_enrollment(&selected)),
                AuthorityChanged("Saved remote changed; review its settings before connecting")
            );
            selected.endpoint()
        }
    }

    /// Enqueue one remote preference update without blocking the event thread.
    /// Returns only admission; `on_done` runs after publication or durable write failure.
    pub fn set_enabled(
        &self,
        view: &ForegroundPane,
        id: &str,
        credential: &str,
        enabled: bool,
        on_done: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.enqueue(
            Change::Enabled(shown(view, id)?, credential.into(), enabled),
            Pending::Preference(Box::new(on_done)),
        )
    }

    pub(super) fn trust_and_enable(
        &self,
        expected: SavedProfile,
        pin: String,
        credential: String,
        on_done: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.enqueue(
            Change::TrustAndEnable(expected, pin, credential),
            Pending::Preference(Box::new(on_done)),
        )
    }

    /// Enqueue one stable session ID toggle; the callback reports the durable result.
    pub fn set_session(
        &self,
        view: &ForegroundPane,
        id: &str,
        credential: &str,
        session: &str,
        enabled: bool,
        on_done: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.enqueue(
            Change::Session(shown(view, id)?, credential.into(), session.into(), enabled),
            Pending::Preference(Box::new(on_done)),
        )
    }

    /// Enqueue clearing all preferences. Forget the device key only after `on_done`
    /// confirms durable success; neither operation mutates the saved enrollments.
    pub fn clear_preferences(
        &self,
        _view: &ForegroundPane,
        on_done: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.enqueue(
            Change::ClearPreferences,
            Pending::Preference(Box::new(on_done)),
        )
    }

    fn enqueue(&self, change: Change, receipt: Pending) -> Result<()> {
        let mut pending = self.0.pending.borrow_mut();
        ensure!(
            pending.len() < SETTINGS_CAPACITY,
            "Host settings queue is full"
        );
        self.0.jobs.try_send(change).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("Host settings queue is full"),
            mpsc::error::TrySendError::Closed(_) => {
                anyhow::anyhow!("Host settings worker stopped")
            }
        })?;
        pending.push_back(receipt);
        Ok(())
    }

    fn run_editor(&self, view: &ForegroundPane, change: Change) {
        view.set_profile_busy(true);
        view.set_profile_error(SharedString::default());
        let revoked = change.invalidated().map(|id| {
            (self.0.invalidate)(id);
            id.to_owned()
        });
        let pending = Pending::Editor {
            revoked,
            message: change.receipt(),
            removing: matches!(change, Change::Remove(_)),
        };
        if let Err(error) = self.enqueue(change, pending) {
            finish_with_error(view, error);
        }
    }

    fn complete(&self, view: &ForegroundPane, completion: Completion) {
        let pending = self
            .0
            .pending
            .borrow_mut()
            .pop_front()
            .expect("one host settings receipt per admitted job");
        match pending {
            Pending::Editor {
                revoked,
                message,
                removing,
            } => {
                view.set_profile_open(false);
                view.set_profile_busy(false);
                let removed = removing
                    && completion.profiles.as_ref().is_some_and(|profiles| {
                        revoked
                            .as_deref()
                            .is_some_and(|id| profiles.entry(id).is_none())
                    });
                if let Some(profiles) = completion.profiles {
                    self.publish(view, profiles, revoked.as_deref());
                }
                match completion.result {
                    Ok(()) => {
                        if let Some(message) = message {
                            view.set_message(message.into());
                        }
                    }
                    Err(error) => show_error(view, error),
                }
                if removed && can_edit(view) {
                    view.invoke_restore_navigation_focus();
                }
            }
            Pending::Preference(on_done) => {
                if let Some(profiles) = completion.profiles {
                    self.publish(view, profiles, None);
                }
                on_done(completion.result);
            }
        }
    }

    fn publish(&self, view: &ForegroundPane, profiles: HostProfiles, revoked: Option<&str>) {
        let previous = view.get_saved_hosts();
        if let Some(previous) = previous.as_any().downcast_ref::<RemoteRows>() {
            let same_rows = {
                let expected = previous.profiles.borrow();
                for saved in expected.entries() {
                    let id = saved.id();
                    if revoked != Some(id)
                        && profiles
                            .entry(id)
                            .is_none_or(|current| !current.same_enrollment(saved))
                    {
                        (self.0.invalidate)(id);
                    }
                }
                expected.entries().len() == profiles.entries().len()
                    && expected
                        .entries()
                        .iter()
                        .zip(profiles.entries())
                        .all(|(expected, current)| expected.same_enrollment(current))
            };
            if same_rows {
                previous.profiles.replace(profiles);
                (self.0.changed)(previous.profiles.borrow().entries());
                return;
            }
        }
        let rows = Rc::new(RemoteRows::project(profiles));
        view.set_saved_hosts(ModelRc::from(rows.clone()));
        (self.0.changed)(rows.profiles.borrow().entries());
    }
}

fn finish_with_error(view: &ForegroundPane, error: anyhow::Error) {
    view.set_profile_open(false);
    view.set_profile_busy(false);
    show_error(view, error);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_settings_are_bounded_until_receipts_are_published() {
        let (jobs, mut queued) = mpsc::channel(SETTINGS_CAPACITY);
        let store = SavedHost(Rc::new(Binding {
            path: Path::new("unused").into(),
            jobs,
            pending: RefCell::new(VecDeque::new()),
            invalidate: Box::new(|_| {}),
            changed: Box::new(|_| {}),
        }));
        let pending = || Pending::Preference(Box::new(|_| {}));
        for _ in 0..SETTINGS_CAPACITY {
            store.enqueue(Change::ClearPreferences, pending()).unwrap();
            assert!(matches!(queued.try_recv(), Ok(Change::ClearPreferences)));
        }
        assert!(store.enqueue(Change::ClearPreferences, pending()).is_err());
        assert!(queued.try_recv().is_err());
        assert!(store.0.pending.borrow_mut().pop_front().is_some());
        assert!(store.enqueue(Change::ClearPreferences, pending()).is_ok());
        assert!(matches!(queued.try_recv(), Ok(Change::ClearPreferences)));
    }
}
