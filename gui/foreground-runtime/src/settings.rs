use super::{Config, HostPin, HostProfile, SavedProfile};
use anyhow::{Context, Result, ensure};
use bkpr_foreground_transport::HostProfiles;
use bkpr_mobile_preview::{CatalogRoute, ForegroundPane, HostDraft, SavedRemote};
use slint::{ComponentHandle, Model, ModelRc, ModelTracker, SharedString};
use std::{
    any::Any,
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    thread,
};
use tokio::sync::oneshot;

/// An app-private catalog shared by the foreground remote editor and connection workers.
#[derive(Clone)]
pub struct SavedHost(Arc<Path>);

enum Editor {
    Add,
    Edit(SavedProfile),
}

enum Change {
    Load,
    Add(HostProfile),
    Edit(SavedProfile, HostProfile),
    Remove(SavedProfile),
}

impl Change {
    fn apply(self, path: &Path) -> Result<HostProfiles> {
        match self {
            Self::Load => HostProfiles::load(path),
            Self::Add(next) => HostProfiles::add(path, next),
            Self::Edit(expected, next) => HostProfiles::replace(path, &expected, next),
            Self::Remove(expected) => HostProfiles::remove(path, &expected),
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
            Self::Load => None,
            Self::Add(_) | Self::Edit(_, _) => Some("Remote saved. Connect when ready."),
            Self::Remove(_) => Some("Remote deleted. Your device key is unchanged."),
        }
    }
}

struct RemoteRows {
    profiles: HostProfiles,
    rows: Vec<SavedRemote>,
}

impl RemoteRows {
    fn project(profiles: HostProfiles) -> ModelRc<SavedRemote> {
        let rows = profiles
            .entries()
            .iter()
            .map(|saved| SavedRemote {
                id: saved.id().into(),
                profile: draft(saved.profile()),
            })
            .collect();
        ModelRc::new(Self { profiles, rows })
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
        .and_then(|model| model.profiles.entry(id))
        .cloned()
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
    /// Bind one window to a file in a caller-owned private directory. Confirmed
    /// edits and deletions synchronously revoke the exact remote before writing.
    pub fn bind(
        view: &ForegroundPane,
        path: PathBuf,
        on_invalidated: impl Fn(&str) + 'static,
    ) -> Self {
        let owner = Self(path.into());
        let invalidate = Rc::new(on_invalidated);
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
        let (weak, store, revoke) = (view.as_weak(), owner.clone(), invalidate.clone());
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
            store.run(&view, change, &revoke);
        });
        let (weak, store, revoke) = (view.as_weak(), owner.clone(), invalidate.clone());
        view.on_remove_remote(move |id| {
            let Some(view) = weak.upgrade().filter(can_edit) else {
                return;
            };
            match shown(&view, &id) {
                Ok(expected) => store.run(&view, Change::Remove(expected), &revoke),
                Err(error) => show_error(&view, error),
            }
        });
        owner.run(view, Change::Load, &invalidate);
        owner
    }

    /// Capture the exact revision associated with the displayed remote ID, without I/O.
    pub fn selection(view: &ForegroundPane, id: &str) -> Result<SavedProfile> {
        ensure!(
            !view.get_profile_busy() && !view.get_profile_open(),
            "Finish editing remotes before connecting"
        );
        shown(view, id)
    }

    /// On the connection worker, reject a removed or replaced revision before opening any socket.
    pub fn endpoint(&self, selected: SavedProfile) -> Result<(Config, HostPin)> {
        ensure!(
            HostProfiles::load(&self.0)?.entry(selected.id()) == Some(&selected),
            "Saved remote changed; review its settings before connecting"
        );
        Ok(selected.endpoint())
    }

    fn run(&self, view: &ForegroundPane, change: Change, invalidate: &Rc<impl Fn(&str) + 'static>) {
        view.set_profile_busy(true);
        view.set_profile_error(SharedString::default());
        let already_revoked = change.invalidated().map(|id| {
            invalidate(id);
            id.to_owned()
        });
        let receipt = change.receipt();
        let removing = matches!(change, Change::Remove(_));
        let (finished, result) =
            oneshot::channel::<(Option<HostProfiles>, Option<anyhow::Error>)>();
        let weak = view.as_weak();
        let invalidate = invalidate.clone();
        let waiting = slint::spawn_local(async move {
            let result = result.await.context("host settings worker stopped");
            let Some(view) = weak.upgrade() else {
                return;
            };
            let mut removed = false;
            match result {
                Ok((profiles, error)) => {
                    if let Some(profiles) = profiles {
                        removed = removing
                            && already_revoked
                                .as_deref()
                                .is_some_and(|id| profiles.entry(id).is_none());
                        let previous = view.get_saved_hosts();
                        if let Some(previous) = previous.as_any().downcast_ref::<RemoteRows>() {
                            for saved in previous.profiles.entries() {
                                let id = saved.id();
                                if already_revoked.as_deref() != Some(id)
                                    && profiles.entry(id) != Some(saved)
                                {
                                    invalidate(id);
                                }
                            }
                        }
                        view.set_saved_hosts(RemoteRows::project(profiles));
                    }
                    if let Some(error) = error {
                        show_error(&view, error);
                    } else if let Some(message) = receipt {
                        view.set_message(message.into());
                    }
                }
                Err(error) => show_error(&view, error),
            }
            view.set_profile_open(false);
            view.set_profile_busy(false);
            if removed && can_edit(&view) {
                view.invoke_restore_navigation_focus();
            }
        });
        let waiting = match waiting {
            Ok(waiting) => waiting,
            Err(error) => {
                finish_with_error(view, anyhow::Error::new(error));
                return;
            }
        };
        let path = self.0.clone();
        let started = thread::Builder::new()
            .name("bkpr-host-settings".into())
            .spawn(move || {
                let (profiles, error) = match change.apply(&path) {
                    Ok(profiles) => (Some(profiles), None),
                    Err(error) => {
                        // A CAS loss or directory-sync error can leave different bytes on disk.
                        let reread = receipt.and_then(|_| HostProfiles::load(&path).ok());
                        (reread, Some(error))
                    }
                };
                let _ = finished.send((profiles, error));
            });
        if let Err(error) = started {
            waiting.abort();
            finish_with_error(
                view,
                anyhow::Error::new(error).context("starting host settings worker"),
            );
        }
    }
}

fn finish_with_error(view: &ForegroundPane, error: anyhow::Error) {
    view.set_profile_open(false);
    view.set_profile_busy(false);
    show_error(view, error);
}
