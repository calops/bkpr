use super::{App, Background, FormKind, graphical_input};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{KeyEvent, MouseAction, MouseButton, PaneStatus, display::*};
use bkpr_tui_framework::HitMap;

pub(super) enum Stage {
    Inspect { grant: bool },
    Changed { takeover: bool },
}

pub(super) struct Completion {
    target: DisplayTarget,
    epoch: u64,
    modal_epoch: u64,
    stage: Stage,
    control: DisplayControl,
}

impl App {
    pub(super) fn focused_display_target(&self) -> Option<DisplayTarget> {
        let pane = self.state.focused.as_deref()?;
        let display = self
            .registry
            .graphical_panes
            .iter()
            .find(|display| display.id == pane)?;
        Some(DisplayTarget {
            session_instance_id: self.display_runtime.clone()?,
            pane_id: display.id.clone(),
            source_id: display.source.id.clone(),
            source_generation: display.source.generation,
        })
    }

    pub(super) fn inspect_display_control(&mut self, grant: bool) -> Result<()> {
        let target = self
            .focused_display_target()
            .context("focus a graphical pane first")?;
        self.queue_display_control(target, DisplayAction::Inspect {}, Stage::Inspect { grant })
    }

    pub(super) fn queue_display_control(
        &mut self,
        target: DisplayTarget,
        action: DisplayAction,
        stage: Stage,
    ) -> Result<()> {
        ensure!(
            !self.options.read_only,
            "read-only client cannot change display control"
        );
        let epoch = self.selection_epoch;
        let modal_epoch = self.modal_epoch;
        let socket = self.socket.clone();
        let key = format!("display-control:{}", target.pane_id);
        let updating = matches!(stage, Stage::Changed { .. });
        self.jobs.submit(key.clone(), move || {
            let response = socket.display_request(DisplayRequest {
                target: target.clone(),
                action,
            })?;
            let DisplayResponse::Control { control } = response else {
                anyhow::bail!("expected a display controller receipt");
            };
            Ok(Background::DisplayControl(Box::new(Completion {
                target,
                epoch,
                modal_epoch,
                stage,
                control,
            })))
        })?;
        if updating && let Some(form) = self.state.form.as_mut() {
            form.pending = Some(key);
            form.error = None;
        }
        Ok(())
    }

    pub(super) fn complete_display_control(
        &mut self,
        completion: Completion,
        form_pending: bool,
    ) -> Result<()> {
        let Completion {
            target,
            epoch,
            modal_epoch,
            stage,
            control,
        } = completion;
        if form_pending {
            self.cancel_modal_after_display_receipt();
        }
        if self.backgrounded
            || self.selection_epoch != epoch
            || self.focused_display_target().as_ref() != Some(&target)
        {
            return Ok(());
        }
        match stage {
            Stage::Inspect { grant } => {
                if self.modal_epoch != modal_epoch
                    || !self.host_focused
                    || self.state.prefix
                    || self.state.form.is_some()
                    || self.picker_open()
                    || self.clipboard_prompt_open()
                    || self.role_prompt().is_some()
                    || self.sidebar_menu.is_some()
                    || self.diagnostic_active()
                    || self.image_viewer.is_some()
                {
                    return Ok(());
                }
                if control.geometry.is_none() {
                    self.notify("This display supports observation only".into());
                    return Ok(());
                }
                let mut agents = Vec::new();
                if grant {
                    let Some(display) = self
                        .registry
                        .graphical_panes
                        .iter()
                        .find(|display| display.id == target.pane_id)
                    else {
                        return Ok(());
                    };
                    for pane in &self.registry.panes {
                        if pane.workspace_id.as_ref() != Some(&display.workspace_id)
                            || pane.status != PaneStatus::Running
                        {
                            continue;
                        }
                        if let Some(managed) =
                            pane.harness.as_ref().and_then(|h| h.managed.as_ref())
                            && let Some(binding) = managed.conversation.as_ref()
                        {
                            agents.push((
                                format!("{} · {}", managed.launch_id, pane.title),
                                DisplayAgent {
                                    launch_id: managed.launch_id.clone(),
                                    binding_generation: binding.generation,
                                },
                            ));
                        }
                    }
                    if agents.is_empty() {
                        self.notify("No live bound agents in this display's workspace".into());
                        return Ok(());
                    }
                }
                self.open_form(
                    FormKind::DisplayControl {
                        target,
                        control,
                        agents,
                        grant,
                    },
                    String::new(),
                )?;
            }
            Stage::Changed { takeover } => {
                self.display_input = None;
                self.submitted_display = None;
                if takeover {
                    ensure!(
                        matches!(control.holder, Some(DisplayController::Attachment { .. })),
                        "takeover returned no user controller"
                    );
                    let pane = target.pane_id.clone();
                    if self
                        .graphical_views
                        .get(&pane)
                        .and_then(|view| view.view.as_ref())
                        .and_then(|view| view.geometry())
                        != control.geometry
                    {
                        self.graphical_views.remove(&pane);
                    }
                    let release_error = self.display_release_error.clone();
                    let wake = self.jobs.progress_wake();
                    self.display_input = Some(graphical_input::Input::start(
                        self.socket.clone(),
                        target,
                        control.revision,
                        move |error| {
                            *release_error.lock().unwrap() = Some(error);
                            wake();
                        },
                    )?);
                    self.leave_sidebar();
                    self.notify("You control this graphical display".into());
                } else {
                    self.notify("Display control granted to the selected agent".into());
                }
            }
        }
        Ok(())
    }

    fn cancel_modal_after_display_receipt(&mut self) {
        if let Some(form) = self.state.form.as_mut() {
            form.pending = None;
        }
        self.cancel_modal();
    }

    fn display_input_geometry(&self) -> Option<DisplayGeometry> {
        if self.options.read_only
            || self.backgrounded
            || self.socket.is_revoked()
            || self.state.prefix
            || self.chat.visible()
            || self.role_prompt().is_some()
            || !self.application_has_focus()
            || self.resize_capturing()
            || self.overlays.keyboard_owner().is_some()
        {
            return None;
        }
        let input = self.display_input.as_ref()?;
        if self.state.focused.as_ref() != Some(&input.target.pane_id)
            || self.display_runtime.as_ref() != Some(&input.target.session_instance_id)
        {
            return None;
        }
        let graphical = self.graphical_views.get(&input.target.pane_id)?;
        if graphical.source.id != input.target.source_id
            || graphical.source.generation != input.target.source_generation
        {
            return None;
        }
        let view = graphical.view.as_ref()?;
        let (fit, geometry) = self.submitted_display?;
        (view.geometry() == Some(geometry) && view.scene()?.fit() == fit).then_some(geometry)
    }

    pub(super) fn retire_display_inspection(&mut self) {
        self.modal_epoch = self.modal_epoch.wrapping_add(1);
    }

    pub(super) fn invalidate_display_submission(&mut self) {
        self.submitted_display = None;
        if let Some(input) = self.display_input.as_mut() {
            input.release();
        }
    }

    pub(super) fn settle_display_focus(&mut self) {
        let release_error = self.display_release_error.lock().unwrap().take();
        if let Some(error) = release_error {
            self.report_failure("Graphical release wasn't confirmed.", &error);
        }
        if self
            .display_input
            .as_ref()
            .is_some_and(graphical_input::Input::active_gesture)
            && self.display_input_geometry().is_none()
            && let Some(input) = self.display_input.as_mut()
        {
            input.release();
        }
    }

    pub(super) fn display_key(&mut self, event: &KeyEvent) {
        if let Some(geometry) = self.display_input_geometry()
            && let Some(input) = self.display_input.as_mut()
            && let Err(error) = input.key(geometry, event, self.key_events_report_releases)
        {
            input.release();
            self.report_failure("Graphical keyboard input stopped.", &error);
        }
    }

    pub(super) fn display_pointer(
        &mut self,
        hits: &HitMap,
        pane: &str,
        position: (u16, u16),
        button: MouseButton,
        action: MouseAction,
    ) {
        if let Some(geometry) = self.display_input_geometry()
            && self
                .display_input
                .as_ref()
                .is_some_and(|input| input.target.pane_id == pane)
        {
            let point = self
                .graphical_scene(pane)
                .and_then(|view| view.source_at(pane, hits, position.0, position.1));
            let input = self.display_input.as_mut().unwrap();
            if let Err(error) = input.pointer(geometry, point, button, action) {
                input.release();
                self.report_failure("Graphical pointer input stopped.", &error);
            }
        } else {
            self.settle_display_focus();
        }
    }
}
