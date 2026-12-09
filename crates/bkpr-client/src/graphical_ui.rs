use super::{App, Background, FormKind, graphical_input};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{KeyEvent, MouseAction, MouseButton, PaneStatus, display::*};
use bkpr_tui_framework::HitMap;
use termwiz::input::Modifiers;

pub(super) enum Stage {
    Inspect,
    Granted,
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
            .find(|display| display.id == pane && display.managed)?;
        Some(DisplayTarget {
            session_instance_id: self.display_runtime.clone()?,
            pane_id: display.id.clone(),
            source_id: display.source.id.clone(),
            source_generation: display.source.generation,
        })
    }

    fn is_focused_display_target(&self, target: &DisplayTarget) -> bool {
        self.state.focused.as_ref() == Some(&target.pane_id)
            && self.display_runtime.as_ref() == Some(&target.session_instance_id)
            && self.registry.graphical_panes.iter().any(|pane| {
                pane.managed
                    && pane.id == target.pane_id
                    && pane.source.id == target.source_id
                    && pane.source.generation == target.source_generation
            })
    }

    pub(super) fn inspect_display_grant(&mut self) -> Result<()> {
        let target = self
            .focused_display_target()
            .context("focus a graphical pane first")?;
        self.queue_display_control(target, DisplayAction::Inspect {}, Stage::Inspect)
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
        let updating = matches!(stage, Stage::Granted);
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
            Stage::Inspect => {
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
                    if let Some(managed) = pane.harness.as_ref().and_then(|h| h.managed.as_ref())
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
                self.open_form(
                    FormKind::DisplayControl {
                        target,
                        control,
                        agents,
                    },
                    String::new(),
                )?;
            }
            Stage::Granted => {
                self.notify("Display control granted to the selected agent".into());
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

    fn graphical_input_eligible(&self) -> bool {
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
            return false;
        }
        self.colors.graphics.supported()
    }

    fn display_stamp(
        &self,
        pane: &str,
    ) -> Option<(bkpr_tui_framework::pixel_view::Fit, DisplayGeometry)> {
        let graphical = self.graphical_views.get(pane)?;
        let view = graphical.view.as_ref()?;
        let (fit, geometry) = graphical.submitted.get()?;
        (view.geometry() == Some(geometry) && view.scene()?.fit() == fit).then_some((fit, geometry))
    }

    fn ready_display_target(
        &self,
    ) -> Option<(bkpr_tui_framework::pixel_view::Fit, DisplayGeometry)> {
        let input = self.display_input.as_ref()?;
        if !self.is_focused_display_target(&input.target) {
            return None;
        }
        let graphical = self.graphical_views.get(&input.target.pane_id)?;
        if graphical.source.id != input.target.source_id
            || graphical.source.generation != input.target.source_generation
        {
            return None;
        }
        self.display_stamp(&input.target.pane_id)
    }

    fn input_for_focused_display(&mut self) -> Result<&mut graphical_input::Input> {
        let target = self
            .focused_display_target()
            .context("focus a graphical pane first")?;
        if let Some(input) = &mut self.display_input {
            input.select(target);
        } else {
            let release_error = self.display_release_error.clone();
            let wake = self.jobs.progress_wake();
            self.display_input = Some(graphical_input::Input::start(
                self.socket.clone(),
                target,
                move |error| {
                    if let Some(error) = error {
                        *release_error.lock().unwrap() = Some(error);
                    }
                    wake();
                },
            )?);
        }
        Ok(self.display_input.as_mut().unwrap())
    }

    pub(super) fn claim_display_focus(&mut self) {
        if !self.graphical_input_eligible() || self.focused_display_target().is_none() {
            return;
        }
        self.admitted_display = None;
        if let Err(error) = self
            .input_for_focused_display()
            .and_then(graphical_input::Input::focus)
        {
            self.report_failure("Couldn't acquire graphical focus.", &error);
        }
    }

    pub(super) fn retire_display_inspection(&mut self) {
        self.modal_epoch = self.modal_epoch.wrapping_add(1);
    }

    pub(super) fn invalidate_display_submission(&mut self) {
        self.admitted_display = None;
        for graphical in self.graphical_views.values() {
            graphical.submitted.set(None);
        }
        if let Some(input) = self.display_input.as_mut() {
            input.release();
        }
    }

    pub(super) fn settle_display_focus(&mut self) {
        let release_error = self.display_release_error.lock().unwrap().take();
        if let Some(error) = release_error {
            self.report_failure("Graphical release wasn't confirmed.", &error);
        }
        let current = self.graphical_input_eligible()
            && self
                .display_input
                .as_ref()
                .is_some_and(|input| self.is_focused_display_target(&input.target));
        let stamp = (current && self.admitted_display.is_some())
            .then(|| {
                self.state
                    .focused
                    .as_deref()
                    .and_then(|pane| self.display_stamp(pane))
            })
            .flatten();
        let mut reopen = None;
        if let Some(input) = self.display_input.as_mut() {
            if (input.has_bare_focus() && !current)
                || (self.admitted_display.is_some() && self.admitted_display != stamp)
            {
                self.admitted_display = None;
                input.release();
            }
            if current
                && let Some(confirmed) = input.focus_geometry()
                && let Some(graphical) = self.graphical_views.get(&input.target.pane_id)
                && graphical.source.id == input.target.source_id
                && graphical.source.generation == input.target.source_generation
                && let Some(needs_baseline) = graphical
                    .view
                    .as_ref()
                    .map_or(Some(true), |view| view.focus_rebaseline(confirmed))
            {
                input.settle_focus_geometry();
                if needs_baseline {
                    reopen = Some(input.target.pane_id.clone());
                }
            }
            if let Some(error) = input.take_error() {
                self.report_failure("Graphical input wasn't confirmed.", &error);
            }
        }
        if let Some(pane) = reopen {
            self.view_failures.remove(&pane);
            if !self
                .graphical_views
                .get_mut(&pane)
                .and_then(|graphical| graphical.view.as_mut())
                .is_some_and(|view| view.reopen_observation())
            {
                self.graphical_views.remove(&pane);
            }
            (self.jobs.progress_wake())();
        }
    }

    pub(super) fn observe_display_modifier(&mut self, event: &KeyEvent, index: usize) {
        self.key_events_report_releases = true;
        let bit = 1 << index;
        match event.action {
            bkpr_protocol::KeyAction::Press => self.physical_display_modifiers |= bit,
            bkpr_protocol::KeyAction::Release => {
                self.physical_display_modifiers &= !bit;
                self.display_key(event);
            }
            bkpr_protocol::KeyAction::Repeat => {}
        }
    }

    pub(super) fn display_key(&mut self, event: &KeyEvent) {
        if !self.graphical_input_eligible() {
            return;
        }
        let Some(stamp) = self
            .state
            .focused
            .as_deref()
            .and_then(|pane| self.display_stamp(pane))
        else {
            return;
        };
        let reports_releases = self.key_events_report_releases;
        let modifiers = self.physical_display_modifiers;
        let input = if event.action == bkpr_protocol::KeyAction::Press {
            self.input_for_focused_display()
        } else {
            if self.ready_display_target() != Some(stamp) {
                return;
            }
            Ok(self.display_input.as_mut().unwrap())
        };
        match input.and_then(|input| input.key(stamp.1, event, reports_releases, modifiers)) {
            Ok(()) => self.admitted_display = Some(stamp),
            Err(error) => {
                if let Some(input) = &mut self.display_input {
                    input.release();
                }
                self.report_failure("Graphical keyboard input stopped.", &error);
            }
        }
    }

    pub(super) fn display_pointer(
        &mut self,
        hits: &HitMap,
        pane: &str,
        position: (u16, u16),
        button: MouseButton,
        action: MouseAction,
        modifiers: Modifiers,
    ) {
        if !self.graphical_input_eligible() || self.state.focused.as_deref() != Some(pane) {
            return;
        }
        let Some(stamp) = self.display_stamp(pane) else {
            if action == MouseAction::Press {
                self.select_current_lease();
            }
            return;
        };
        let point = self
            .graphical_scene(pane)
            .and_then(|view| view.source_at(pane, hits, position.0, position.1));
        let modifiers = if action == MouseAction::Press {
            graphical_input::PointerModifiers::from_report(
                self.physical_display_modifiers,
                super::selection::mouse_modifiers(modifiers),
            )
        } else {
            graphical_input::PointerModifiers::default()
        };
        if action == MouseAction::Press && point.is_none() {
            self.select_current_lease();
            return;
        }
        let input = if action == MouseAction::Press && point.is_some() {
            self.input_for_focused_display()
        } else {
            if self.ready_display_target() != Some(stamp) {
                return;
            }
            Ok(self.display_input.as_mut().unwrap())
        };
        match input.and_then(|input| input.pointer(stamp.1, point, button, action, modifiers)) {
            Ok(()) => self.admitted_display = Some(stamp),
            Err(error) => {
                if let Some(input) = &mut self.display_input {
                    input.release();
                }
                self.report_failure("Graphical pointer input stopped.", &error);
            }
        }
    }
}
