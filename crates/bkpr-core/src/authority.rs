//! Pane-local view capabilities, inspection lifetimes and independent size arbitration.
use anyhow::{Result, bail};
use bkpr_protocol::{Size, ViewInfo, ViewSpec, valid_size};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

static ACTIVITY: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_activity() -> u64 {
    ACTIVITY.fetch_add(1, Ordering::Relaxed) + 1
}

/// Retained attachment policy and local activity/inspection state.
pub struct ViewRecord {
    /// Opaque attachment identity.
    pub id: String,
    pub(crate) client: Option<Arc<crate::registry::sessions::ClientLease>>,
    /// Accepted visibility, sizing eligibility, input and clipboard policy.
    pub spec: ViewSpec,
    /// Monotonic activity order used for sizing owner selection.
    pub activity: u64,
    clipboard_activity: u64,
    deferred_activation: Option<u64>,
    /// Inspection lifetime changes only when visibility is revoked/restored;
    /// sizing activity and independent capability updates do not retire a drag.
    pub(crate) inspection_epoch: u64,
    /// Distance above live output in retained rows.
    pub scrollback_offset: u64,
    /// Last liveness refresh; unauthenticated local views expire when idle.
    pub last_seen: Instant,
}
impl ViewRecord {
    pub(crate) fn live(&self) -> bool {
        self.client.as_ref().is_none_or(|client| client.is_active())
    }
    fn stale_at(&self, now: Instant) -> bool {
        !self.live()
            || (self.client.is_none()
                && now.saturating_duration_since(self.last_seen) > Duration::from_secs(10))
    }
    pub(crate) fn snapshot(&self) -> ViewInfo {
        ViewInfo {
            id: self.id.clone(),
            spec: self.spec.clone(),
            activity: self.activity,
            scrollback_offset: self.scrollback_offset,
        }
    }
}

pub(crate) struct TerminalFocus {
    pub(crate) client: Arc<crate::registry::sessions::ClientLease>,
    pub(crate) view: String,
    pub(crate) activity: u64,
}

/// View registry and desired size lease for one pane.
#[derive(Default)]
pub struct Authority {
    /// Retained attachments keyed by their identities.
    pub views: BTreeMap<String, ViewRecord>,
    /// Explicit size lease, or `None` for latest-eligible arbitration.
    pub pinned: Option<(String, Size)>,
    latest_activation: u64,
    terminal_focus: Option<(String, u64)>,
    /// Revision of accepted attachment and lease changes.
    pub generation: u64,
}
impl Authority {
    pub(crate) fn set_terminal_focus(&mut self, view: Option<&str>, activity: u64) {
        if self
            .terminal_focus
            .as_ref()
            .is_some_and(|(current, _)| Some(current.as_str()) == view)
        {
            return;
        }
        self.terminal_focus = view
            .filter(|id| {
                self.views.get(*id).is_some_and(|view| {
                    view.client.is_some()
                        && view.spec.input
                        && view.spec.kitty_graphics
                        && eligible(view)
                })
            })
            .map(|id| (id.to_owned(), activity));
    }

    pub(crate) fn focus_eligible(&self, id: &str) -> bool {
        self.views
            .get(id)
            .is_some_and(|view| view.spec.input && eligible(view))
    }

    pub(crate) fn take_deferred_activation(&mut self, id: &str) -> Option<u64> {
        self.views.get_mut(id)?.deferred_activation.take()
    }

    pub(crate) fn terminal_focus(&self) -> Option<TerminalFocus> {
        let (id, activity) = self.terminal_focus.as_ref()?;
        let view = self.views.get(id)?;
        let client = view.client.as_ref()?;
        (view.spec.input && view.spec.kitty_graphics && eligible(view)).then(|| TerminalFocus {
            client: client.clone(),
            view: id.clone(),
            activity: *activity,
        })
    }

    pub(crate) fn matches_terminal_focus(&self, stamp: &TerminalFocus) -> bool {
        self.terminal_focus.as_ref().is_some_and(|(id, activity)| {
            id == &stamp.view
                && *activity == stamp.activity
                && self.views.get(id).is_some_and(|view| {
                    view.spec.input
                        && view.spec.kitty_graphics
                        && eligible(view)
                        && view
                            .client
                            .as_ref()
                            .is_some_and(|client| Arc::ptr_eq(client, &stamp.client))
                })
        })
    }

    /// Refresh liveness; reject unknown views or a revoked client attachment.
    pub fn touch(&mut self, id: &str) -> Result<()> {
        let view = self
            .views
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        if let Some(client) = &view.client {
            client.ensure_active()?;
        }
        view.last_seen = Instant::now();
        Ok(())
    }
    /// Revoke dead-client and expired unowned views, returning their identities.
    pub fn expire(&mut self, now: Instant) -> Vec<String> {
        let stale = self
            .views
            .values()
            .filter(|v| v.stale_at(now))
            .map(|v| v.id.clone())
            .collect::<Vec<_>>();
        for id in &stale {
            let _ = self.detach(id);
        }
        stale
    }
    /// Add an unowned local view; reject invalid terminal dimensions.
    pub fn attach(&mut self, spec: ViewSpec) -> Result<String> {
        self.attach_at(spec, None, next_activity())
    }

    pub(crate) fn attach_at(
        &mut self,
        spec: ViewSpec,
        client: Option<Arc<crate::registry::sessions::ClientLease>>,
        activity: u64,
    ) -> Result<String> {
        self.attach_with_activation(spec, client, activity, false)
    }

    pub(crate) fn attach_deferred(
        &mut self,
        spec: ViewSpec,
        client: Arc<crate::registry::sessions::ClientLease>,
        activity: u64,
    ) -> Result<String> {
        anyhow::ensure!(
            !spec.visible && !spec.interactive && !spec.clipboard,
            "deferred activation requires a hidden view without sizing or clipboard authority"
        );
        self.attach_with_activation(spec, Some(client), activity, true)
    }

    fn attach_with_activation(
        &mut self,
        spec: ViewSpec,
        client: Option<Arc<crate::registry::sessions::ClientLease>>,
        admission: u64,
        deferred: bool,
    ) -> Result<String> {
        if let Some(client) = &client {
            client.ensure_active()?;
        }
        valid_size(spec.size)?;
        let id = Uuid::new_v4().to_string();
        let activity = if spec.visible && spec.interactive {
            admission
        } else {
            0
        };
        self.latest_activation = self.latest_activation.max(activity);
        let clipboard_activity = if spec.visible && spec.clipboard {
            admission
        } else {
            0
        };
        self.views.insert(
            id.clone(),
            ViewRecord {
                id: id.clone(),
                client,
                spec,
                activity,
                clipboard_activity,
                deferred_activation: deferred.then_some(admission),
                inspection_epoch: 1,
                scrollback_offset: 0,
                last_seen: Instant::now(),
            },
        );
        self.generation += 1;
        Ok(id)
    }
    pub(crate) fn update(&mut self, id: &str, spec: ViewSpec, activity: Option<u64>) -> Result<()> {
        valid_size(spec.size)?;
        if activity.is_some() && (!spec.visible || !spec.interactive) {
            bail!("activation requires a visible, sizing-eligible view");
        }
        let view = self
            .views
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        if !view.live() {
            bail!("client attachment detached");
        }
        if view.spec.visible != spec.visible {
            view.inspection_epoch = view
                .inspection_epoch
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("view inspection epoch exhausted"))?;
        }
        if !spec.visible || !spec.clipboard {
            view.clipboard_activity = 0;
        } else if let Some(activity) = activity {
            view.clipboard_activity = view.clipboard_activity.max(activity);
        } else if !view.spec.visible || !view.spec.clipboard {
            view.clipboard_activity = next_activity();
        }
        if !spec.visible || !spec.interactive {
            view.activity = 0;
            view.deferred_activation = None;
        } else {
            let candidate = if activity.is_some() {
                view.deferred_activation = None;
                activity
            } else if !view.spec.visible || !view.spec.interactive {
                view.deferred_activation
            } else {
                None
            };
            if let Some(activity) = candidate.filter(|activity| *activity > self.latest_activation)
            {
                self.latest_activation = activity;
                view.activity = activity;
            }
        }
        if self
            .terminal_focus
            .as_ref()
            .is_some_and(|(focused, _)| focused == id)
            && !(spec.input && spec.kitty_graphics && spec.visible && spec.interactive)
        {
            self.terminal_focus = None;
        }
        view.spec = spec;
        view.last_seen = Instant::now();
        if self.pinned.as_ref().is_some_and(|(owner, _)| owner == id) && !eligible(view) {
            self.pinned = None;
        }
        self.generation += 1;
        Ok(())
    }
    /// Record accepted interaction; return whether terminal sizing ownership changed.
    pub(crate) fn activate_view(&mut self, id: &str, activity: u64) -> bool {
        let Some(view) = self.views.get_mut(id).filter(|view| view.live()) else {
            return false;
        };
        Self::activate(
            view,
            activity,
            &mut self.latest_activation,
            &mut self.generation,
        )
    }

    pub(crate) fn activate_client(
        &mut self,
        client: &Arc<crate::registry::sessions::ClientLease>,
        activity: u64,
    ) -> bool {
        let Some(view) = self
            .views
            .values_mut()
            .filter(|view| {
                eligible(view)
                    && view
                        .client
                        .as_ref()
                        .is_some_and(|owner| Arc::ptr_eq(owner, client))
            })
            .max_by_key(|view| view.activity)
        else {
            return false;
        };
        Self::activate(
            view,
            activity,
            &mut self.latest_activation,
            &mut self.generation,
        )
    }

    fn activate(
        view: &mut ViewRecord,
        activity: u64,
        latest: &mut u64,
        generation: &mut u64,
    ) -> bool {
        if clipboard_eligible(view) {
            view.clipboard_activity = view.clipboard_activity.max(activity);
        }
        if !eligible(view) || activity <= *latest {
            return false;
        }
        let changed = view.activity == 0 || view.activity != *latest;
        view.activity = activity;
        *latest = activity;
        *generation += u64::from(changed);
        changed
    }

    pub(crate) fn resize_without_activity(&mut self, id: &str, size: Size) -> Result<()> {
        valid_size(size)?;
        let view = self
            .views
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        if !view.live() {
            bail!("client attachment detached");
        }
        if size != view.spec.size {
            view.spec.size = size;
            self.generation += 1;
        }
        view.last_seen = Instant::now();
        Ok(())
    }

    /// Remove a view and release its pin; reject unknown identities.
    pub fn detach(&mut self, id: &str) -> Result<()> {
        if self.views.remove(id).is_none() {
            bail!("stale view");
        }
        if self.pinned.as_ref().is_some_and(|(owner, _)| owner == id) {
            self.pinned = None;
        }
        self.generation += 1;
        Ok(())
    }
    /// Return the explicit pin or latest live, visible, interactive view's desired size.
    pub fn owner(&self) -> Option<(&str, Size)> {
        if let Some((id, size)) = &self.pinned {
            return Some((id, *size));
        }
        self.views
            .values()
            .filter(|v| eligible(v) && v.activity != 0)
            .max_by_key(|v| v.activity)
            .map(|v| (v.id.as_str(), v.spec.size))
    }
    pub(crate) fn require_color_owner(&self, id: &str) -> Result<()> {
        if self.owner().is_some_and(|(owner, _)| owner == id)
            && self.views.get(id).is_some_and(|view| {
                view.spec.visible && view.spec.interactive && !view.stale_at(Instant::now())
            })
        {
            Ok(())
        } else {
            bail!("only current size owner may seed terminal colors");
        }
    }
    /// Acquire or release a size pin; reject ineligible views, foreign pins or invalid sizes.
    pub fn pin(&mut self, id: &str, size: Option<Size>) -> Result<()> {
        let view = self
            .views
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        if !eligible(view) {
            bail!("view is not size eligible");
        }
        if let Some((owner, _)) = &self.pinned
            && owner != id
        {
            bail!("another view owns the pin");
        }
        if let Some(size) = size {
            valid_size(size)?;
        }
        self.pinned = size.map(|size| (id.to_owned(), size));
        self.generation += 1;
        Ok(())
    }
    /// Require a live input-authorized view; sizing eligibility is not an input grant.
    pub fn input(&self, id: &str) -> Result<()> {
        let view = self
            .views
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        if !view.live() {
            bail!("client attachment detached");
        }
        if !view.spec.input {
            bail!("input capability denied");
        }
        Ok(())
    }
    /// Require a live, visible clipboard grant independently of sizing or keyboard input.
    pub(crate) fn clipboard(&self, id: &str) -> Result<()> {
        let view = self
            .views
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        anyhow::ensure!(clipboard_eligible(view), "clipboard capability denied");
        Ok(())
    }

    /// Select the latest live, visible clipboard-authorized view, independently of sizing.
    pub fn clipboard_owner(&self) -> Option<String> {
        self.views
            .values()
            .filter(|view| clipboard_eligible(view) && view.clipboard_activity != 0)
            .max_by_key(|view| view.clipboard_activity)
            .map(|view| view.id.clone())
    }
    pub(crate) fn check_client(
        &self,
        id: &str,
        client: Option<&Arc<crate::registry::sessions::ClientLease>>,
    ) -> Result<()> {
        if let Some(client) = client {
            client.ensure_active()?;
        }
        let view = self
            .views
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("stale view"))?;
        let matches = match (&view.client, client) {
            (None, None) => true,
            (Some(owner), Some(client)) if Arc::ptr_eq(owner, client) => {
                client.ensure_active()?;
                true
            }
            _ => false,
        };
        if !matches {
            bail!("view belongs to a different client authority");
        }
        Ok(())
    }
}
fn eligible(view: &ViewRecord) -> bool {
    view.live() && view.spec.visible && view.spec.interactive
}

fn clipboard_eligible(view: &ViewRecord) -> bool {
    view.live() && view.spec.visible && view.spec.clipboard
}
#[cfg(test)]
mod tests {
    use super::*;
    fn spec(cols: u16) -> ViewSpec {
        ViewSpec {
            size: Size {
                cols,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            interactive: true,
            visible: true,
            input: false,
            clipboard: false,
            kitty_graphics: false,
        }
    }
    #[test]
    fn clipboard_follows_interaction_without_granting_sizing() {
        let mut authority = Authority::default();
        let policy = |cols, interactive| {
            let mut view = spec(cols);
            view.input = true;
            view.clipboard = true;
            view.interactive = interactive;
            view
        };
        let desktop = authority.attach(policy(80, true)).unwrap();
        let mobile = authority.attach(policy(40, false)).unwrap();
        assert_eq!(authority.owner().unwrap().0, desktop);
        assert_eq!(
            authority.clipboard_owner().as_deref(),
            Some(mobile.as_str())
        );

        authority.activate_view(&desktop, next_activity());
        assert_eq!(authority.owner().unwrap().0, desktop);
        assert_eq!(
            authority.clipboard_owner().as_deref(),
            Some(desktop.as_str())
        );

        authority.activate_view(&mobile, next_activity());
        assert_eq!(authority.owner().unwrap().0, desktop);
        assert_eq!(
            authority.clipboard_owner().as_deref(),
            Some(mobile.as_str())
        );

        let mut revoked = policy(40, false);
        revoked.clipboard = false;
        authority.update(&mobile, revoked, None).unwrap();
        assert_eq!(
            authority.clipboard_owner().as_deref(),
            Some(desktop.as_str())
        );
    }

    #[test]
    fn latest_eligible_and_pin_release_are_deterministic() {
        let mut a = Authority::default();
        let first = a.attach(spec(80)).unwrap();
        let second = a.attach(spec(40)).unwrap();
        assert_eq!(a.owner().unwrap().0, second);
        a.pin(&first, Some(spec(90).size)).unwrap();
        a.update(&second, spec(50), Some(next_activity())).unwrap();
        assert_eq!(a.owner().unwrap().1.cols, 90);
        a.detach(&first).unwrap();
        assert_eq!(a.owner().unwrap().0, second);
        let mut hidden = spec(20);
        hidden.visible = false;
        a.update(&second, hidden, None).unwrap();
        assert!(a.owner().is_none());
    }

    #[test]
    fn late_geometry_and_old_activation_cannot_displace_a_new_owner() {
        let mut authority = Authority::default();
        let admitted_earlier = next_activity();
        let owner = authority.attach(spec(92)).unwrap();
        let delayed = authority
            .attach_at(spec(61), None, admitted_earlier)
            .unwrap();
        authority.update(&delayed, spec(62), None).unwrap();
        authority
            .resize_without_activity(&delayed, spec(63).size)
            .unwrap();
        assert_eq!(authority.owner(), Some((owner.as_str(), spec(92).size)));
        assert!(!authority.activate_view(&delayed, admitted_earlier));
        assert!(authority.activate_view(&delayed, next_activity()));
        assert_eq!(authority.owner(), Some((delayed.as_str(), spec(63).size)));
    }

    #[test]
    fn geometry_updates_preserve_the_foreground_owner_until_it_detaches() {
        let mut authority = Authority::default();
        let background = authority.attach(spec(80)).unwrap();
        let foreground = authority.attach(spec(100)).unwrap();
        authority
            .resize_without_activity(&background, spec(96).size)
            .unwrap();
        assert_eq!(
            authority.owner(),
            Some((foreground.as_str(), spec(100).size))
        );
        authority.detach(&foreground).unwrap();
        assert_eq!(
            authority.owner(),
            Some((background.as_str(), spec(96).size))
        );
    }
    #[test]
    fn size_and_input_authority_are_independent_and_stale_views_fail() {
        let mut a = Authority::default();
        let reader = a.attach(spec(80)).unwrap();
        assert_eq!(a.owner().unwrap().0, reader);
        assert!(a.input(&reader).is_err());
        let mut writer = spec(40);
        writer.input = true;
        writer.visible = false;
        let writer = a.attach(writer).unwrap();
        assert!(a.input(&writer).is_ok());
        assert_eq!(a.owner().unwrap().0, reader);
        a.detach(&writer).unwrap();
        assert!(a.input(&writer).is_err());
        assert!(a.update(&writer, spec(90), None).is_err());
    }
    #[test]
    fn expired_pinned_owner_releases_to_live_view_without_input_grant() {
        let mut a = Authority::default();
        let first = a.attach(spec(80)).unwrap();
        let second = a.attach(spec(40)).unwrap();
        a.pin(&first, Some(spec(90).size)).unwrap();
        assert!(a.require_color_owner(&first).is_ok());
        assert!(a.require_color_owner(&second).is_err());
        let now = Instant::now();
        a.views.get_mut(&first).unwrap().last_seen = now - Duration::from_secs(11);
        assert!(a.require_color_owner(&first).is_err());
        assert!(a.require_color_owner(&second).is_err());
        assert_eq!(a.expire(now), vec![first.clone()]);
        assert_eq!(a.owner().unwrap().0, second);
        assert!(a.require_color_owner(&second).is_ok());
        assert!(a.input(&first).is_err());
    }
    #[test]
    fn many_views_preserve_sizing_and_release_authority_on_detach_and_expiry() {
        let mut authority = Authority::default();
        let views = (0..160)
            .map(|_| authority.attach(spec(80)).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(authority.views.len(), views.len());
        assert_eq!(authority.owner().unwrap().0, views.last().unwrap());
        authority.pin(&views[0], Some(spec(90).size)).unwrap();
        authority.detach(&views[0]).unwrap();
        assert_eq!(authority.owner().unwrap().0, views.last().unwrap());
        assert!(authority.input(&views[0]).is_err());
        let expired = authority.expire(Instant::now() + Duration::from_secs(11));
        assert_eq!(expired.len(), views.len() - 1);
        assert!(authority.views.is_empty());
        assert!(authority.owner().is_none());
        assert!(authority.pinned.is_none());
    }
}
