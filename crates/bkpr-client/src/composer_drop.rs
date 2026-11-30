use super::{
    App,
    chat::DraftTarget,
    composer_files::{DraftFile, select_uris},
    jobs::Jobs,
};
use crate::tree::Owner;
use anyhow::Result;
use bkpr_tui_framework::Rect;
use bkpr_tui_framework::dnd::{Device, Event, MachineId};
use std::{
    io::Write,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Destination {
    owner: Owner,
    rect: Rect,
}

impl Destination {
    fn contains(self, cell: Option<(u16, u16)>) -> bool {
        cell.is_some_and(|(x, y)| {
            x >= self.rect.x
                && x - self.rect.x < self.rect.width
                && y >= self.rect.y
                && y - self.rect.y < self.rect.height
        })
    }
}

struct Hover {
    target: DraftTarget,
    accepted: bool,
}

struct Transfer {
    target: DraftTarget,
    deadline: Instant,
    selecting: bool,
}

#[derive(Default)]
enum Machine {
    #[default]
    Unrequested,
    LookingUp,
    Available(MachineId),
    Unavailable,
}

enum Work {
    Identify(Option<MachineId>),
    Select(Vec<DraftFile>),
}

#[derive(Default)]
pub(super) struct ComposerDrop {
    machine: Machine,
    destination: Option<Destination>,
    hover: Option<Hover>,
    transfer: Option<Transfer>,
    worker: Option<Jobs<Work>>,
}

impl ComposerDrop {
    pub(super) fn owner(&self) -> Option<Owner> {
        self.destination.map(|destination| destination.owner)
    }

    pub(super) fn poll(&self) -> Option<libc::pollfd> {
        let worker = self.worker.as_ref().filter(|worker| worker.is_full())?;
        Some(libc::pollfd {
            fd: worker.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
    }

    pub(super) fn timeout(&self, timeout: i32, now: Instant) -> i32 {
        self.transfer.as_ref().map_or(timeout, |transfer| {
            timeout.min(
                transfer
                    .deadline
                    .saturating_duration_since(now)
                    .as_micros()
                    .div_ceil(1000) as i32,
            )
        })
    }

    pub(super) fn present(
        &mut self,
        app: &mut App,
        owner: Owner,
        visible: bool,
        device: &mut Device,
        out: &mut impl Write,
        now: Instant,
    ) -> Result<bool> {
        let eligible = visible
            && device.supported()
            && !matches!(self.machine, Machine::Unavailable)
            && app.composer_drop_eligible();
        let destination = eligible
            .then(|| app.chat.composer_drop_rect())
            .flatten()
            .map(|rect| Destination { owner, rect });
        let mut changed = false;
        // A valid release already fixed the authority. Drawing the transfer status
        // can move the composer, so only eligibility and draft changes retire it now.
        let same_transfer = self.transfer.is_some() && eligible && self.owner() == Some(owner);
        if !self.target_current(app) || (!same_transfer && self.destination != destination) {
            changed = self.transfer.is_some();
            self.retire(Some(app), device, out)?;
            self.destination = destination;
        }
        if self
            .transfer
            .as_ref()
            .is_some_and(|transfer| now >= transfer.deadline)
        {
            self.fail(app, device, out, "Timed out reading the dropped file list.")?;
            self.destination = destination;
            changed = true;
        }
        if let Some(worker) = self.worker.as_mut().filter(|worker| worker.is_full()) {
            for completion in worker.latest()? {
                let files = match completion.result {
                    Ok(Work::Identify(machine)) => {
                        self.machine = machine.map_or(Machine::Unavailable, Machine::Available);
                        continue;
                    }
                    Err(_) if matches!(self.machine, Machine::LookingUp) => {
                        self.machine = Machine::Unavailable;
                        continue;
                    }
                    Ok(Work::Select(files)) => Ok(files),
                    Err(error) => Err(error),
                };
                let Some(transfer) = self.transfer.take() else {
                    continue;
                };
                app.chat.end_stage(&transfer.target);
                changed = true;
                let staged = files.and_then(|files| {
                    app.chat
                        .stage_files(&transfer.target, files)
                        .map_err(anyhow::Error::msg)
                });
                if let Err(error) = &staged {
                    app.chat.draft_failure(&transfer.target, error.to_string());
                }
                device.finish(out, staged.is_ok())?;
                self.destination = destination;
                if destination.is_none() {
                    device.unregister(out)?;
                }
            }
        }
        if self.destination.is_some() {
            match &self.machine {
                Machine::Unrequested => {
                    self.machine = if self
                        .submit("composer-drop-machine", || {
                            Ok(Work::Identify(MachineId::local()))
                        })
                        .is_ok()
                    {
                        Machine::LookingUp
                    } else {
                        Machine::Unavailable
                    };
                }
                Machine::Available(machine) => device.register(out, machine)?,
                Machine::LookingUp | Machine::Unavailable => {}
            }
        }
        Ok(changed)
    }

    pub(super) fn has_gesture(&self) -> bool {
        self.hover.is_some() || self.transfer.is_some()
    }

    fn target_current(&self, app: &App) -> bool {
        self.transfer
            .as_ref()
            .map(|transfer| &transfer.target)
            .or_else(|| self.hover.as_ref().map(|hover| &hover.target))
            .is_none_or(|target| {
                app.chat
                    .is_current_draft_target(target, app.options.read_only)
            })
    }

    pub(super) fn retire(
        &mut self,
        app: Option<&mut App>,
        device: &mut Device,
        out: &mut impl Write,
    ) -> Result<()> {
        if let Some(transfer) = self.transfer.take()
            && let Some(app) = app
        {
            app.chat.end_stage(&transfer.target);
            app.chat.redraw();
        }
        if self.hover.take().is_some_and(|hover| hover.accepted) && device.registered() {
            device.status(out, false)?;
        }
        self.destination = None;
        device.unregister(out)?;
        Ok(())
    }

    fn fail(
        &mut self,
        app: &mut App,
        device: &mut Device,
        out: &mut impl Write,
        message: &str,
    ) -> Result<()> {
        if let Some(transfer) = &self.transfer {
            app.chat.draft_failure(&transfer.target, message.to_owned());
        }
        self.retire(Some(app), device, out)
    }

    pub(super) fn event(
        &mut self,
        app: &mut App,
        event: Event,
        device: &mut Device,
        out: &mut impl Write,
    ) -> Result<()> {
        let Some(destination) = self.destination else {
            return Ok(());
        };
        if !app.composer_drop_eligible()
            || !self.target_current(app)
            || (self.transfer.is_none() && app.chat.composer_drop_rect() != Some(destination.rect))
        {
            return self.retire(Some(app), device, out);
        }
        match event {
            Event::Move {
                cell,
                copy_uri_list,
            } => {
                if self.transfer.is_some() {
                    return self.retire(Some(app), device, out);
                }
                let accept = copy_uri_list
                    && destination.contains(cell)
                    && !self.worker.as_ref().is_some_and(Jobs::is_full);
                if let Some(hover) = &mut self.hover {
                    hover.accepted = accept;
                } else if accept {
                    self.hover = app
                        .chat
                        .draft_target(app.options.read_only)
                        .map(|target| Hover {
                            target,
                            accepted: true,
                        });
                }
                device.status(out, self.hover.as_ref().is_some_and(|hover| hover.accepted))?;
            }
            Event::Leave => {
                if self.transfer.is_some() {
                    return self.retire(Some(app), device, out);
                }
                self.hover = None;
            }
            Event::Drop {
                cell,
                uri_list_index,
            } => {
                if self.transfer.is_some() {
                    return self.retire(Some(app), device, out);
                }
                if let Some(Hover {
                    target,
                    accepted: true,
                }) = self.hover.take()
                    && let Some(index) = uri_list_index
                    && destination.contains(cell)
                    && app.chat.begin_stage(&target)
                {
                    self.transfer = Some(Transfer {
                        target,
                        deadline: Instant::now() + TIMEOUT,
                        selecting: false,
                    });
                    app.chat.redraw();
                    device.request(out, index)?;
                } else {
                    device.finish(out, false)?;
                }
            }
            Event::UriList(bytes) => {
                if self
                    .transfer
                    .as_ref()
                    .is_some_and(|transfer| !transfer.selecting)
                {
                    match self.submit("composer-drop-files", move || {
                        select_uris(&bytes).map(Work::Select)
                    }) {
                        Ok(()) => self.transfer.as_mut().unwrap().selecting = true,
                        Err(error) => self.fail(
                            app,
                            device,
                            out,
                            &format!("Couldn't select dropped files: {error:#}"),
                        )?,
                    }
                }
            }
            Event::Failed(message) => self.fail(app, device, out, message)?,
        }
        Ok(())
    }

    fn submit(
        &mut self,
        key: &str,
        work: impl FnOnce() -> Result<Work> + Send + 'static,
    ) -> Result<()> {
        if self.worker.is_none() {
            self.worker = Some(Jobs::new(1)?);
        }
        self.worker.as_mut().unwrap().submit(key.into(), work)
    }
}

impl App {
    fn composer_drop_eligible(&self) -> bool {
        !self.backgrounded
            && !self.state.sidebar.active
            && !self.state.prefix
            && self.state.form.is_none()
            && !self.resize_capturing()
            && self.sidebar_menu.is_none()
            && !self.picker_open()
            && !self.clipboard_prompt_open()
            && self.role_prompt().is_none()
            && self.image_viewer.is_none()
            && !self.diagnostic_active()
            && self.chat.can_target_draft(self.options.read_only)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_based_cells_in_the_painted_body_hit() {
        let target = Destination {
            owner: Owner {
                slot: 0,
                generation: 1,
            },
            rect: Rect {
                x: 12,
                y: 19,
                width: 3,
                height: 2,
            },
        };
        for inside in [(12, 19), (14, 20)] {
            assert!(target.contains(Some(inside)));
        }
        for outside in [
            None,
            Some((11, 19)),
            Some((15, 20)),
            Some((12, 18)),
            Some((14, 21)),
        ] {
            assert!(!target.contains(outside));
        }
    }
}
