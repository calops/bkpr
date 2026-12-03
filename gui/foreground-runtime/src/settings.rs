use super::{Config, HostPin, HostProfile};
use anyhow::{Context, Result, ensure};
use bkpr_mobile_preview::{CatalogRoute, ForegroundPane, HostDraft};
use slint::ComponentHandle;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

/// One private host profile shared by the foreground editor and the next explicit connection.
#[derive(Clone)]
pub struct SavedHost(Arc<Path>);

#[derive(Clone, Copy)]
enum After {
    Refresh,
    Open,
    Saved,
    Forgotten,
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

impl SavedHost {
    /// Bind one window to a file in a caller-owned private directory. Initial load only reads local state.
    pub fn bind(view: &ForegroundPane, path: PathBuf) -> Self {
        let owner = Self(path.into());
        let (weak, store) = (view.as_weak(), owner.clone());
        view.on_edit_profile(move || {
            if let Some(view) = weak.upgrade()
                && view.get_can_connect()
                && !view.get_active()
                && !view.get_profile_open()
                && view.get_route() == CatalogRoute::Manage
            {
                store.run(&view, After::Open, HostProfile::load);
            }
        });
        let (weak, store) = (view.as_weak(), owner.clone());
        view.on_save_profile(move |value| {
            if let Some(view) = weak.upgrade()
                && view.get_profile_open()
                && view.get_can_connect()
            {
                let expected = view.get_profile_initial();
                let expected = (!expected.address.is_empty())
                    .then(|| displayed(&expected))
                    .transpose();
                let next = displayed(&value);
                store.run(&view, After::Saved, move |path| {
                    let next = next?;
                    next.save(path, expected?.as_ref())?;
                    Ok(Some(next))
                });
            }
        });
        let (weak, store) = (view.as_weak(), owner.clone());
        view.on_forget_profile(move || {
            if let Some(view) = weak.upgrade()
                && view.get_profile_open()
                && view.get_can_connect()
            {
                let expected = displayed(&view.get_profile_initial());
                store.run(&view, After::Forgotten, move |path| {
                    HostProfile::forget(path, &expected?)?;
                    Ok(None)
                });
            }
        });
        owner.run(view, After::Refresh, HostProfile::load);
        owner
    }

    /// Capture the exact trust and endpoint presented in this window. This does no I/O.
    pub fn selection(view: &ForegroundPane) -> Result<HostProfile> {
        ensure!(
            !view.get_profile_busy() && !view.get_profile_open(),
            "Finish editing the host first"
        );
        displayed(&view.get_profile_initial()).context("Set up the SSH host before connecting")
    }

    /// On the connection worker, reject a removed or replaced profile before opening any socket.
    pub fn endpoint(&self, selected: HostProfile) -> Result<(Config, HostPin)> {
        ensure!(
            HostProfile::load(&self.0)?.as_ref() == Some(&selected),
            "Saved host changed; reopen Edit host before connecting"
        );
        Ok(selected.endpoint())
    }

    fn run(
        &self,
        view: &ForegroundPane,
        after: After,
        perform: impl FnOnce(&Path) -> Result<Option<HostProfile>> + Send + 'static,
    ) {
        if view.get_profile_busy() {
            return;
        }
        view.set_profile_busy(true);
        view.set_profile_error("".into());
        if matches!(after, After::Open) {
            view.set_profile_open(true);
        }
        let weak = view.as_weak();
        let path = self.0.clone();
        let started = thread::Builder::new()
            .name("bkpr-host-settings".into())
            .spawn(move || {
                let result = perform(&path);
                let _ = weak.upgrade_in_event_loop(move |view| {
                    match result {
                        Ok(profile) => {
                            let next = profile.as_ref().map(draft).unwrap_or_default();
                            if view.get_profile_initial() != next {
                                view.set_profile_initial(next);
                            }
                            if matches!(after, After::Saved | After::Forgotten) {
                                view.set_profile_open(false);
                            }
                            match after {
                                After::Saved => {
                                    view.set_message("Host saved. Connect when ready.".into())
                                }
                                After::Forgotten => view.set_message(
                                    "Host forgotten. Your device key is unchanged.".into(),
                                ),
                                _ => (),
                            }
                        }
                        Err(error) => {
                            if matches!(after, After::Open) {
                                // Keep the saved card visible, but do not edit an unverified profile.
                                view.set_profile_open(false);
                            }
                            view.set_profile_error(slint::format!("Host settings: {error:#}"))
                        }
                    }
                    view.set_profile_busy(false);
                });
            });
        if let Err(error) = started {
            if matches!(after, After::Open) {
                view.set_profile_open(false);
            }
            view.set_profile_busy(false);
            view.set_profile_error(slint::format!("Could not open host settings: {error}"));
        }
    }
}
