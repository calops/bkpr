use super::{
    App,
    chat::DraftTarget,
    composer_files::{DraftFile, select_dropped_uris},
    jobs::Jobs,
};
use crate::tree::Owner;
use anyhow::Result;
use bkpr_tui_framework::dnd::{Device, Event, MachineId};
use bkpr_tui_framework::{HitMap, Rect};
use bkpr_unix::{PollFd, PollFlags};
use std::{
    io::Write,
    time::{Duration, Instant},
};
use tokio_util::sync::{CancellationToken, DropGuard};

// On macOS, the source may have to materialize file promises before the client copies them.
const TIMEOUT: Duration = if cfg!(target_os = "macos") {
    Duration::from_secs(60)
} else {
    Duration::from_secs(5)
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Destination {
    owner: Owner,
    rect: Rect,
}

impl Destination {
    fn hits(self, hits: &HitMap, (x, y): (u16, u16)) -> bool {
        self.rect.contains(x, y) && hits.hit_test(x, y) == Some("ui:chat")
    }
}

struct Hover {
    target: DraftTarget,
    cell: (u16, u16),
}

struct Transfer {
    target: DraftTarget,
    deadline: Instant,
    selecting: Option<DropGuard>,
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

    pub(super) fn poll(&self) -> Option<PollFd<'_>> {
        let worker = self.worker.as_ref().filter(|worker| worker.is_full())?;
        Some(PollFd::new(&worker.wake, PollFlags::IN))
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
        hits: Option<&HitMap>,
        device: &mut Device,
        out: &mut impl Write,
        now: Instant,
    ) -> Result<bool> {
        let eligible = hits.is_some()
            && device.supported()
            && !matches!(self.machine, Machine::Unavailable)
            && app.composer_paste_mode();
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
        if self.hover.as_ref().is_some_and(|hover| {
            !destination
                .zip(hits)
                .is_some_and(|(destination, hits)| destination.hits(hits, hover.cell))
        }) {
            self.hover = None;
            device.status(out, false)?;
        }
        if self
            .transfer
            .as_ref()
            .is_some_and(|transfer| now >= transfer.deadline)
        {
            self.fail(app, device, out, "Timed out staging the dropped files.")?;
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
                changed = true;
                let staged = files.and_then(|files| {
                    app.chat
                        .stage_files(&transfer.target, files)
                        .map_err(anyhow::Error::msg)
                });
                app.chat.end_stage(&transfer.target);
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
        if self.hover.take().is_some() && device.registered() {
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
        hits: &HitMap,
        device: &mut Device,
        out: &mut impl Write,
    ) -> Result<()> {
        let Some(destination) = self.destination else {
            return Ok(());
        };
        if !app.composer_paste_mode()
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
                let cell = cell.filter(|&cell| {
                    copy_uri_list
                        && destination.hits(hits, cell)
                        && !self.worker.as_ref().is_some_and(Jobs::is_full)
                });
                if let Some(cell) = cell {
                    if let Some(hover) = &mut self.hover {
                        hover.cell = cell;
                    } else {
                        self.hover = app
                            .chat
                            .draft_target(app.options.read_only)
                            .map(|target| Hover { target, cell });
                    }
                } else {
                    self.hover = None;
                }
                device.status(out, self.hover.is_some())?;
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
                if let Some(Hover { target, .. }) = self.hover.take()
                    && let Some(index) = uri_list_index
                    && cell.is_some_and(|cell| destination.hits(hits, cell))
                    && app.chat.begin_stage(&target)
                {
                    self.transfer = Some(Transfer {
                        target,
                        deadline: Instant::now() + TIMEOUT,
                        selecting: None,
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
                    .is_some_and(|transfer| transfer.selecting.is_none())
                {
                    let cancel = CancellationToken::new();
                    let abandoned = cancel.clone().drop_guard();
                    match self.submit("composer-drop-files", move || {
                        select_dropped_uris(&bytes, &cancel).map(Work::Select)
                    }) {
                        Ok(()) => self.transfer.as_mut().unwrap().selecting = Some(abandoned),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{fixture, size};
    use bkpr_protocol::channels::{ChannelId, ChannelSummary, MembershipMode};
    use bkpr_tui_framework::{Scene, Surface, SurfaceContent, Theme};
    use std::{collections::HashMap, num::NonZeroU32};

    #[test]
    fn hover_and_release_require_the_topmost_painted_composer() {
        let (mut app, _) = fixture();
        app.state.sidebar.active = false;
        crate::app::tests::show_chat(&mut app, "fixture-workspace");
        let channel = ChannelId("fixture-channel".into());
        app.chat.replace_catalog(HashMap::from([(
            channel.clone(),
            ChannelSummary {
                id: channel,
                workspace_id: "fixture-workspace".into(),
                name: "#fixture".into(),
                membership: MembershipMode::WorkspaceWide,
                settings: Default::default(),
                last_sequence: 0,
                read_through: 0,
                unread_attention: false,
                direct: false,
                role_thread: None,
                unread_attention_count: 0,
                open_questions: None,
                question_change: 0,
            },
        )]));
        let size = size();
        let area = Rect {
            x: 2,
            y: 1,
            width: size.cols - 4,
            height: size.rows - 2,
        };
        let theme = Theme::default();
        let backgrounds = [bkpr_protocol::ColorSource::Default; 3];
        app.chat
            .paint(area, size, &theme, false, false, true, backgrounds);
        let rect = app.chat.composer_drop_rect().unwrap();
        let destination = Destination {
            owner: Owner {
                slot: 0,
                generation: 1,
            },
            rect,
        };
        let cell = (rect.x, rect.y);
        let (clear, covered) = {
            let frame = &app.chat.surface().frame;
            let surface = |id, rect| Surface {
                id,
                rect,
                frame,
                palette: None,
                content: SurfaceContent::Cells,
                selection: &[],
                search: &[],
                focused: false,
                faint: false,
            };
            let clear = Scene {
                size,
                surfaces: vec![surface("ui:chat", area)],
            }
            .hit_map();
            let covered = Scene {
                size,
                surfaces: vec![
                    surface("ui:chat", area),
                    surface(
                        "ui:toast",
                        Rect {
                            x: cell.0,
                            y: cell.1,
                            width: 1,
                            height: 1,
                        },
                    ),
                ],
            }
            .hit_map();
            (clear, covered)
        };
        assert!(destination.hits(&clear, (rect.x + rect.width - 1, rect.y + rect.height - 1)));
        assert!(!destination.hits(&clear, (rect.x + rect.width, rect.y)));
        assert!(!destination.hits(&clear, (rect.x, rect.y + rect.height)));

        let mut drop = ComposerDrop {
            destination: Some(destination),
            ..ComposerDrop::default()
        };
        let mut device = Device::default();
        let mut out = Vec::new();
        let moved = || Event::Move {
            cell: Some(cell),
            copy_uri_list: true,
        };
        let released = || Event::Drop {
            cell: Some(cell),
            uri_list_index: Some(NonZeroU32::MIN),
        };

        drop.event(&mut app, moved(), &clear, &mut device, &mut out)
            .unwrap();
        drop.event(&mut app, released(), &clear, &mut device, &mut out)
            .unwrap();
        assert!(drop.transfer.is_some());
        drop.retire(Some(&mut app), &mut device, &mut out).unwrap();
        app.chat
            .paint(area, size, &theme, false, false, true, backgrounds);
        drop.destination = Some(destination);

        drop.event(&mut app, moved(), &covered, &mut device, &mut out)
            .unwrap();
        assert!(!drop.has_gesture(), "an overlay must block hover");
        drop.event(&mut app, moved(), &clear, &mut device, &mut out)
            .unwrap();
        assert!(drop.has_gesture());
        drop.event(&mut app, released(), &covered, &mut device, &mut out)
            .unwrap();
        assert!(
            drop.transfer.is_none(),
            "prior hover cannot authorize a covered release"
        );

        drop.event(&mut app, moved(), &clear, &mut device, &mut out)
            .unwrap();
        assert!(drop.has_gesture());
        let shifted = Rect {
            x: area.x + 1,
            ..area
        };
        app.chat
            .paint(shifted, size, &theme, false, false, true, backgrounds);
        drop.event(&mut app, released(), &clear, &mut device, &mut out)
            .unwrap();
        assert!(
            drop.owner().is_none(),
            "a stale presented destination cannot authorize a release"
        );
    }
}
