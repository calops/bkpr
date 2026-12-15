//! Provider/account policy and cached presentation of supplied native usage facts.
mod details;
mod grouping;

use crate::metadata::clean;
use bkpr_protocol::{
    ColorSource, PaneStatus, RegistrySnapshot,
    usage::{
        AccountUsage, UsageAccountKey, UsageObservation, UsageSeverity, UsageSnapshot, UsageSource,
        UsageThresholds, UsageUnit, UsageWindow, time::RelativeTime,
    },
};
use bkpr_tui_framework::{
    Role,
    metric_card::{Badge, Icon, Layout, Row, Scroll, Viewport},
};
use grouping::{DeadlinePrecision, ReportKey};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::RandomState},
    fmt::Write,
    hash::BuildHasher,
    ops::Range,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Overlay identity for the shared sidebar usage popup.
pub(crate) const SURFACE_ID: &str = "ui:usage";

type Observations<'a> = BTreeMap<UsageAccountKey<'a>, Vec<(&'a UsageSource, &'a AccountUsage)>>;

const AGENT_ICON: &str = "\u{f06a9}";

#[derive(Clone, Copy)]
enum Clock {
    Reset(Option<u64>),
    Expiry(Option<u64>),
    Observation(u64),
}

struct Compact {
    icon: Icon<'static>,
    value_role: Role,
    trailing_role: Role,
    state: &'static str,
    state_role: Role,
    trailing: String,
}

struct DisplayRow {
    label: String,
    value: String,
    fraction: Option<f64>,
    role: Role,
    gauge_role: Role,
    clock: Option<Clock>,
    deadline: Option<Instant>,
    compact: Option<Compact>,
    leading_icon: Option<Icon<'static>>,
    badge: Option<Badge<'static>>,
    deemphasized: bool,
}

impl DisplayRow {
    fn text(label: impl Into<String>, value: impl Into<String>, role: Role) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            fraction: None,
            role,
            gauge_role: role,
            clock: None,
            deadline: None,
            compact: None,
            leading_icon: None,
            badge: None,
            deemphasized: false,
        }
    }
    fn identified(
        icon: Icon<'static>,
        label: impl Into<String>,
        value: impl Into<String>,
        role: Role,
    ) -> Self {
        Self {
            leading_icon: Some(icon),
            ..Self::text(label, value, role)
        }
    }
    fn row(&self) -> Row<'_> {
        if let Some(compact) = &self.compact {
            return Row::Metric {
                deemphasized: self.deemphasized,
                icon: compact.icon,
                label: &self.label,
                value: &self.value,
                value_role: compact.value_role,
                gauge_role: self.gauge_role,
                state: compact.state,
                state_role: compact.state_role,
                fraction: self.fraction,
                trailing: &compact.trailing,
                trailing_role: compact.trailing_role,
                role: self.role,
            };
        }
        match self.fraction {
            Some(fraction) => Row::Gauge {
                deemphasized: self.deemphasized,
                fraction,
                label: &self.label,
                role: self.gauge_role,
                label_role: self.role,
            },
            None => Row::Text {
                deemphasized: self.deemphasized,
                icon: self.leading_icon,
                label: &self.label,
                value: &self.value,
                badge: self.badge,
                role: self.role,
            },
        }
    }
    fn refresh_time(&mut self, now_ms: u64, now: Instant) {
        let relative = match self.clock {
            Some(Clock::Reset(at) | Clock::Expiry(at)) => {
                let expiry = matches!(self.clock, Some(Clock::Expiry(_)));
                let relative = RelativeTime::until_reset(at, now_ms);
                if let Some(compact) = &mut self.compact {
                    compact.trailing.clear();
                    compact.trailing_role = if relative.is_unknown() {
                        Role::Muted
                    } else {
                        self.role
                    };
                    if relative.is_unknown() {
                        compact.trailing.push('?');
                    } else if relative.is_due() {
                        compact
                            .trailing
                            .push_str(if expiry { "past" } else { "due" });
                    } else {
                        write!(&mut compact.trailing, "{relative}").expect("write to String");
                        compact.trailing.retain(|character| character != ' ');
                    }
                } else if expiry {
                    self.value.clear();
                    if relative.is_unknown() {
                        self.value.push_str("Unknown");
                    } else if relative.is_due() {
                        self.value.push_str("Elapsed");
                    } else {
                        write!(&mut self.value, "{relative}").expect("write to String");
                    }
                } else {
                    self.label.clear();
                    if relative.is_unknown() {
                        self.label.push_str("Reset unknown");
                    } else if relative.is_due() {
                        self.label.push_str("Reset due");
                    } else {
                        write!(&mut self.label, "↻ {relative}").expect("write to String");
                    }
                }
                relative
            }
            Some(Clock::Observation(observed)) => {
                let relative = RelativeTime::observation_age(observed, now_ms);
                self.value.clear();
                if relative.is_unknown() {
                    self.value.push_str("Age unknown");
                } else {
                    write!(&mut self.value, "{relative} ago").expect("write to String");
                }
                relative
            }
            None => return,
        };
        self.deadline = relative.next_change_at_ms.and_then(|deadline| {
            now.checked_add(Duration::from_millis(deadline.saturating_sub(now_ms)))
        });
    }
}

struct AccountIcon {
    provider_id: String,
    account_id: Option<String>,
    launch_id: Option<String>,
    local_id: Option<String>,
    slot: u32,
    seen: u64,
}

impl AccountIcon {
    fn key(&self) -> UsageAccountKey<'_> {
        UsageAccountKey {
            provider_id: &self.provider_id,
            account_id: self.account_id.as_deref(),
            launch_id: self.launch_id.as_deref(),
            local_id: self.local_id.as_deref(),
        }
    }
}

#[derive(Default)]
struct IconSlots {
    next: u32,
    free: BTreeSet<u32>,
}

impl IconSlots {
    fn allocate(&mut self) -> u32 {
        self.free.pop_first().unwrap_or_else(|| {
            let slot = self.next;
            self.next += 1;
            slot
        })
    }

    fn release(&mut self, slot: u32) {
        self.free.insert(slot);
        while self.next > 0 && self.free.remove(&(self.next - 1)) {
            self.next -= 1;
        }
    }
}

#[derive(Default)]
struct AccountIcons {
    entries: Vec<AccountIcon>,
    index: HashMap<u64, Vec<usize>>,
    hasher: RandomState,
    slots: HashMap<String, IconSlots>,
    capacity: u32,
    epoch: u64,
    current: usize,
}

impl AccountIcons {
    fn reconcile<'a>(&mut self, keys: impl Iterator<Item = UsageAccountKey<'a>> + Clone) {
        let current = keys.clone().count();
        if current == self.current
            && keys.clone().all(|key| {
                self.position(key)
                    .is_some_and(|position| self.entries[position].seen == self.epoch)
            })
        {
            return;
        }
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("account icon revision exhausted");
        self.current = current;
        for key in keys {
            if let Some(position) = self.position(key) {
                self.entries[position].seen = self.epoch;
                continue;
            }
            let slot = match self.slots.get_mut(key.provider_id) {
                Some(slots) => slots.allocate(),
                None => {
                    let mut slots = IconSlots::default();
                    let slot = slots.allocate();
                    self.slots.insert(key.provider_id.into(), slots);
                    slot
                }
            };
            self.index
                .entry(self.hasher.hash_one(key))
                .or_default()
                .push(self.entries.len());
            self.entries.push(AccountIcon {
                provider_id: key.provider_id.into(),
                account_id: key.account_id.map(str::to_owned),
                launch_id: key.launch_id.map(str::to_owned),
                local_id: key.local_id.map(str::to_owned),
                slot,
                seen: self.epoch,
            });
        }
        let retain = current.saturating_add(256);
        if self.entries.len() > retain {
            self.entries.sort_unstable_by_key(|entry| {
                (entry.seen != self.epoch, std::cmp::Reverse(entry.seen))
            });
            for entry in self.entries.drain(retain..) {
                self.slots
                    .get_mut(entry.provider_id.as_str())
                    .expect("retained provider slots")
                    .release(entry.slot);
            }
            self.slots.retain(|_, slots| slots.next != 0);
            self.index.clear();
            for (position, entry) in self.entries.iter().enumerate() {
                self.index
                    .entry(self.hasher.hash_one(entry.key()))
                    .or_default()
                    .push(position);
            }
        }
        self.capacity = self
            .slots
            .values()
            .map(|slots| slots.next)
            .max()
            .unwrap_or(0);
    }

    fn position(&self, key: UsageAccountKey<'_>) -> Option<usize> {
        self.index
            .get(&self.hasher.hash_one(key))?
            .iter()
            .copied()
            .find(|&position| self.entries[position].key() == key)
    }

    fn slot(&self, key: UsageAccountKey<'_>) -> u32 {
        self.entries[self.position(key).expect("reconciled account icon")].slot
    }

    fn capacity(&self) -> u32 {
        self.capacity
    }
}

/// Cached caller-policy projection of native usage, with viewport-local clocks.
pub(crate) struct State {
    instance_id: Option<String>,
    warned_versions: HashMap<String, u64>,
    warning_epoch: u64,
    warning_cursor: usize,
    snapshot: Option<UsageSnapshot>,
    focus: Focus,
    emphasis: Vec<bool>,
    summary_emphasis: Emphasis,
    details_emphasis: Emphasis,
    rows: Vec<DisplayRow>,
    summary: Vec<DisplayRow>,
    viewport: Viewport,
    thresholds: UsageThresholds,
    columns: u16,
    revision: u64,
    account_icons: AccountIcons,
    icon_palette: crate::project_colors::ProjectPalette,
    icon_palette_initialized: bool,
    disambiguating_icons: bool,
    icons_dirty: bool,
    pub(crate) focused: bool,
}

impl Default for State {
    fn default() -> Self {
        Self::new(UsageThresholds::default())
    }
}

impl State {
    /// Use the application's named used-fraction severity policy.
    pub(crate) fn new(thresholds: UsageThresholds) -> Self {
        Self {
            instance_id: None,
            warned_versions: HashMap::new(),
            warning_epoch: 0,
            warning_cursor: 0,
            snapshot: None,
            focus: Focus::Unscoped,
            emphasis: Vec::new(),
            summary_emphasis: Emphasis::default(),
            details_emphasis: Emphasis::default(),
            rows: vec![DisplayRow::text("No usage reported", "", Role::Muted)],
            summary: vec![DisplayRow::text("No usage reported", "", Role::Muted)],
            viewport: Viewport::default(),
            thresholds,
            columns: 0,
            revision: 0,
            account_icons: AccountIcons::default(),
            icon_palette: crate::project_colors::ProjectPalette::default(),
            icon_palette_initialized: false,
            disambiguating_icons: false,
            icons_dirty: true,
            focused: false,
        }
    }
    /// Resolve account icon accents from the current TUI theme only while disambiguating accounts.
    pub(crate) fn update_icon_palette(&mut self, colors: &bkpr_tui_framework::ColorProbe) {
        if self.disambiguating_icons
            && self
                .icon_palette
                .update(colors, self.account_icons.capacity())
        {
            self.icon_palette_initialized = true;
            self.rebuild();
        }
    }

    /// Reflow native scope notes through the shared framework only when body width changes.
    pub(crate) fn columns(&mut self, columns: u16) {
        if self.columns != columns {
            self.columns = columns;
            self.rebuild();
        }
    }
    /// Revision of visible text/ink inputs, independent of idle render turns.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
    fn deadline(&self, layout: Layout) -> Option<Instant> {
        self.active_rows()[layout.visible()]
            .iter()
            .filter_map(|row| row.deadline)
            .min()
    }
    /// Bound the existing poll by the next visible label change; hidden rows never wake it.
    pub(crate) fn timeout(&self, timeout: i32, layout: Layout, now: Instant) -> i32 {
        self.deadline(layout).map_or(timeout, |deadline| {
            deadline
                .saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(timeout.max(0) as u128) as i32
        })
    }
    /// Refresh only expired visible clocks; unknown or elapsed resets never renew amounts.
    pub(crate) fn tick(&mut self, layout: Layout, now: Instant) {
        if self
            .deadline(layout)
            .is_some_and(|deadline| now >= deadline)
        {
            self.tick_at(layout, now, unix_ms());
        }
    }
    fn tick_at(&mut self, layout: Layout, now: Instant, now_ms: u64) {
        let mut changed = false;
        for row in
            &mut self.viewport.select_mut(&mut self.summary, &mut self.rows)[layout.visible()]
        {
            if row.deadline.is_some_and(|deadline| now >= deadline) {
                row.refresh_time(now_ms, now);
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }
    /// Replace the session baseline, resetting scroll only for a new service incarnation.
    pub(crate) fn update(&mut self, snapshot: UsageSnapshot) {
        if self.instance_id.as_deref() != Some(snapshot.instance_id.as_str()) {
            self.instance_id = Some(snapshot.instance_id.clone());
            self.viewport = Viewport::default();
            self.warned_versions.clear();
        }
        self.warning_epoch = self.warning_epoch.wrapping_add(1);
        let epoch = self.warning_epoch;
        if !self.warned_versions.is_empty() {
            for source in &snapshot.sources {
                if let Some(seen) = self.warned_versions.get_mut(source.launch_id.as_str()) {
                    *seen = epoch;
                }
            }
            self.warned_versions.retain(|_, seen| *seen == epoch);
        }
        self.warning_cursor = 0;
        self.snapshot = Some(snapshot);
        self.icons_dirty = true;
        self.rebuild();
    }
    /// Claim each typed incompatibility once per current live launch and service incarnation.
    /// Transient observer unavailability does not repeat a claim.
    pub(crate) fn next_version_warning(&mut self) -> Option<&UsageSource> {
        let snapshot = self.snapshot.as_ref()?;
        while let Some(source) = snapshot.sources.get(self.warning_cursor) {
            self.warning_cursor += 1;
            if source.live
                && source.report.version_requirement.is_some()
                && !self.warned_versions.contains_key(source.launch_id.as_str())
            {
                self.warned_versions
                    .insert(source.launch_id.clone(), self.warning_epoch);
                return Some(source);
            }
        }
        None
    }
    /// Withdraw cached usage when its observer becomes unavailable.
    pub(crate) fn unavailable(&mut self, reason: &str) {
        self.snapshot = None;
        self.emphasis.clear();
        self.summary_emphasis.clear();
        self.details_emphasis.clear();
        self.rows.clear();
        self.rows
            .push(DisplayRow::text("Usage unavailable", "", Role::Muted));
        self.rows
            .push(DisplayRow::text(clean(reason), "", Role::Muted));
        self.summary.clear();
        self.summary
            .push(DisplayRow::text("Usage unavailable", "", Role::Muted));
        self.revision = self.revision.wrapping_add(1);
    }
    /// Emphasize usage associated with the foreground launch, if any.
    pub(crate) fn focus(&mut self, launch: Option<&str>) {
        if !matches!(&self.focus, Focus::Pane(previous) if previous.as_deref() == launch) {
            self.focus = Focus::Pane(launch.map(str::to_owned));
            self.rebuild_emphasis();
        }
    }

    /// Emphasize usage reported by live launches in the displayed workspace.
    pub(crate) fn focus_workspace(&mut self, workspace: &str, registry: &RegistrySnapshot) {
        let pane_ids = || {
            registry
                .panes
                .iter()
                .filter(|pane| {
                    pane.status == PaneStatus::Running
                        && pane.workspace_id.as_deref() == Some(workspace)
                })
                .map(|pane| pane.id.as_str())
        };
        match &mut self.focus {
            Focus::Workspace {
                id,
                revision,
                panes,
            } if id == workspace => {
                if *revision == registry.revision {
                    return;
                }
                *revision = registry.revision;
                if pane_ids().try_fold(0, |n, id| panes.contains(id).then_some(n + 1))
                    == Some(panes.len())
                {
                    return;
                }
                let mut next = HashSet::with_capacity(panes.len());
                next.extend(pane_ids().map(str::to_owned));
                let changed = self.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.sources.iter().any(|source| {
                        source.live
                            && (panes.contains(&source.pane_id) != next.contains(&source.pane_id))
                    })
                });
                *panes = next;
                if !changed {
                    return;
                }
            }
            _ => {
                self.focus = Focus::Workspace {
                    id: workspace.into(),
                    revision: registry.revision,
                    panes: pane_ids().map(str::to_owned).collect(),
                };
            }
        }
        self.rebuild_emphasis();
    }
    /// Number of projected display rows, including framework-reflowed scope notes.
    pub(crate) fn len(&self) -> usize {
        self.active_rows().len()
    }
    /// Retained display-row offset for the shared metric viewport.
    pub(crate) fn viewport(&self) -> Viewport {
        self.viewport
    }
    fn active_rows(&self) -> &[DisplayRow] {
        self.viewport.select(&self.summary, &self.rows)
    }

    /// Switch the shared card's summary/details presentation without dropping native facts.
    pub(crate) fn toggle_details(&mut self) {
        self.viewport.toggle_details();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Apply keyboard or pointer scrolling against the current popup geometry.
    pub(crate) fn scroll(&mut self, scroll: Scroll, layout: Layout) {
        self.viewport.scroll(scroll, layout);
    }
    /// Borrow cached semantic content without formatting on the render path.
    pub(crate) fn rows(&self) -> impl Iterator<Item = Row<'_>> + Clone {
        self.active_rows().iter().map(DisplayRow::row)
    }

    fn rebuild(&mut self) {
        self.rebuild_at(unix_ms(), Instant::now());
    }
    fn rebuild_at(&mut self, now_ms: u64, now: Instant) {
        self.project(now_ms, now, true);
    }

    fn rebuild_emphasis(&mut self) {
        self.project(unix_ms(), Instant::now(), false);
    }

    fn project(&mut self, now_ms: u64, now: Instant, rebuild_rows: bool) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let mut groups = Observations::new();
        for source in &snapshot.sources {
            for usage in &source.report.accounts {
                let account = &usage.account;
                groups
                    .entry(account.key(&source.launch_id))
                    .or_default()
                    .push((source, usage));
            }
        }
        let mut provider_counts = BTreeMap::<&str, usize>::new();
        for key in groups.keys() {
            *provider_counts.entry(key.provider_id).or_default() += 1;
        }
        if self.icons_dirty {
            let was_disambiguating = self.disambiguating_icons;
            self.disambiguating_icons = provider_counts.values().any(|count| *count > 1);
            if self.disambiguating_icons {
                self.account_icons.reconcile(
                    groups
                        .keys()
                        .copied()
                        .filter(|key| provider_counts[key.provider_id] > 1),
                );
                if !self.icon_palette_initialized {
                    self.icon_palette.update(
                        &bkpr_tui_framework::ColorProbe::default(),
                        self.account_icons.capacity(),
                    );
                    self.icon_palette_initialized = true;
                }
            } else if was_disambiguating {
                self.account_icons.reconcile(std::iter::empty());
            }
            self.icons_dirty = false;
        }
        let relevance = self.focus.relevance(snapshot, &provider_counts);
        let relevant = |key| relevance.as_ref().is_none_or(|scope| scope.matches(key));
        if !rebuild_rows
            && groups
                .keys()
                .copied()
                .map(relevant)
                .eq(self.emphasis.iter().copied())
        {
            return;
        }
        self.emphasis.clear();
        self.emphasis.extend(groups.keys().copied().map(relevant));
        if !rebuild_rows {
            if self.apply_emphasis() {
                self.revision = self.revision.wrapping_add(1);
            }
            return;
        }

        self.summary_emphasis.clear();
        self.details_emphasis.clear();

        let mut classes = HashMap::new();
        let mut reports = Vec::<SummaryReport<'_>>::new();
        let mut summary_class = vec![None; groups.len()];
        for (index, (key, observations)) in groups.iter().enumerate() {
            if key.account_id.is_some() || provider_counts[key.provider_id] < 2 {
                continue;
            }
            let (source, usage) = observations[0];
            if source.opencode_workspace_id(&usage.account).is_some()
                || !matches!(&usage.observation, UsageObservation::Available { windows, .. } if !windows.is_empty())
            {
                continue;
            }
            let signature = (
                key.provider_id,
                source.live,
                ReportKey::new(usage, DeadlinePrecision::Second),
            );
            let class = *classes.entry(signature).or_insert_with(|| {
                let class = reports.len();
                reports.push(SummaryReport {
                    source,
                    usage,
                    last_launch: &source.launch_id,
                    agents: 0,
                    accounts: Accounts::new(index),
                });
                class
            });
            reports[class].include(index, source, usage, now_ms);
            summary_class[index] = Some(class);
        }

        self.summary.clear();
        let mut summary_provider = None;
        for (index, (key, observations)) in groups.iter().enumerate() {
            let folded = summary_class[index]
                .map(|class| &mut reports[class])
                .filter(|report| report.agents > 1);
            if folded
                .as_ref()
                .is_some_and(|report| report.accounts.first != index)
            {
                continue;
            }
            let &(source, usage) = observations
                .iter()
                .max_by_key(|(source, usage)| observation_order(source, usage, None, now_ms))
                .expect("nonempty account group");
            let display_observation = folded.as_ref().map(|report| (report.source, report.usage));
            let observations = display_observation
                .as_ref()
                .map_or(observations.as_slice(), std::slice::from_ref);
            let multiple = provider_counts[key.provider_id] > 1;
            let (name, brand) = provider_brand(usage);
            let icon = if folded.is_some() {
                brand
            } else {
                account_ink(
                    brand,
                    *key,
                    multiple,
                    &self.account_icons,
                    &self.icon_palette,
                )
            };
            let role = if source.live { Role::Base } else { Role::Muted };
            let starts_provider = summary_provider != Some(key.provider_id);
            let start = self.summary.len();
            if let Some(report) = folded.as_ref() {
                if starts_provider {
                    self.summary_emphasis.heading(start);
                }
                let mut row = DisplayRow::text(
                    if starts_provider { &name } else { "Unverified" },
                    report.agents.to_string(),
                    if starts_provider { Role::Base } else { role },
                );
                row.badge = Some(Badge {
                    glyph: AGENT_ICON,
                    deemphasized: false,
                });
                self.summary.push(row);
            } else {
                if starts_provider && (multiple || provider_counts.len() > 1) {
                    self.summary_emphasis.heading(start);
                    self.summary.push(DisplayRow::text(&name, "", Role::Base));
                }
                if multiple {
                    self.summary.push(DisplayRow::text(
                        account_label(usage).unwrap_or_else(|| "Unverified report".into()),
                        "",
                        role,
                    ));
                }
            }
            summary_provider = Some(key.provider_id);
            let mut windows = BTreeMap::<&str, (&UsageSource, u64, &UsageWindow)>::new();
            for &(source, usage) in observations {
                if let UsageObservation::Available {
                    windows: reported, ..
                } = &usage.observation
                {
                    for window in reported {
                        let order = observation_order(source, usage, Some(window), now_ms);
                        let observed_at = order.0;
                        let entry =
                            windows
                                .entry(&window.id)
                                .or_insert((source, observed_at, window));
                        if order > entry.0.freshness_key(entry.1) {
                            *entry = (source, observed_at, window);
                        }
                    }
                }
            }
            let mut live = self.summary.len() > start && source.live;
            if windows.is_empty() {
                live |= source.live;
                self.summary
                    .push(DisplayRow::identified(icon, "Unavailable", "", Role::Muted));
            }
            for (_, (source, _, window)) in windows {
                live |= source.live;
                let fraction = window.used_fraction();
                let role = if source.live { Role::Base } else { Role::Muted };
                let severity = severity(self.thresholds, source.live, fraction);
                let mut summary =
                    DisplayRow::text(window_caption(window), compact_amount(window), role);
                summary.fraction = fraction;
                summary.gauge_role = severity;
                summary.clock = Some(if matches!(window.unit, UsageUnit::Resets {}) {
                    Clock::Expiry(window.next_expiry_at_ms)
                } else {
                    Clock::Reset(window.resets_at_ms)
                });
                summary.compact = Some(Compact {
                    icon,
                    value_role: if !source.live || summary.value == "?" {
                        Role::Muted
                    } else if matches!(window.unit, UsageUnit::Fraction {}) && fraction.is_some() {
                        severity
                    } else {
                        Role::Base
                    },
                    trailing_role: role,
                    state: match (!source.live, window.limited == Some(true)) {
                        (true, true) => "\u{f02da}\u{f033e}",
                        (true, false) => "\u{f02da}",
                        (false, true) => "\u{f033e}",
                        (false, false) => "",
                    },
                    state_role: role,
                    trailing: String::new(),
                });
                self.summary.push(summary);
            }
            self.summary_emphasis.groups.push(GroupEmphasis {
                rows: start..self.summary.len(),
                accounts: folded.map_or_else(
                    || Accounts::new(index),
                    |report| std::mem::replace(&mut report.accounts, Accounts::new(index)),
                ),
                live,
            });
        }
        if self.summary.is_empty() {
            self.summary
                .push(DisplayRow::text("No usage reported", "", Role::Muted));
        }
        self.rows.clear();
        build_details(
            &mut self.rows,
            &mut self.details_emphasis,
            groups,
            &provider_counts,
            (&self.account_icons, &self.icon_palette),
            (self.columns, self.thresholds),
            now_ms,
        );
        for row in self.rows.iter_mut().chain(&mut self.summary) {
            row.refresh_time(now_ms, now);
        }
        self.apply_emphasis();
        self.revision = self.revision.wrapping_add(1);
    }

    fn apply_emphasis(&mut self) -> bool {
        let summary = self
            .summary_emphasis
            .apply(&mut self.summary, &self.emphasis);
        let details = self.details_emphasis.apply(&mut self.rows, &self.emphasis);
        self.viewport.select(&[summary], &[details])[0]
    }
}

enum Focus {
    Unscoped,
    Pane(Option<String>),
    Workspace {
        id: String,
        revision: u64,
        panes: HashSet<String>,
    },
}

#[derive(Default)]
struct Relevance<'a> {
    credentials: HashSet<UsageAccountKey<'a>>,
}

impl Focus {
    fn relevance<'a>(
        &self,
        snapshot: &'a UsageSnapshot,
        provider_counts: &BTreeMap<&str, usize>,
    ) -> Option<Relevance<'a>> {
        if matches!(self, Self::Unscoped) {
            return None;
        }
        let mut relevance = Relevance::default();
        for source in snapshot.sources.iter().filter(|source| {
            source.live
                && match self {
                    Self::Unscoped => unreachable!(),
                    Self::Pane(launch) => launch.as_deref() == Some(&source.launch_id),
                    Self::Workspace { panes, .. } => panes.contains(&source.pane_id),
                }
        }) {
            if source.report.active.is_empty() {
                relevance.credentials.extend(
                    source
                        .report
                        .accounts
                        .iter()
                        .map(|usage| usage.account.key(&source.launch_id)),
                );
            }
            for selection in &source.report.active {
                if selection.account_id.is_some() || selection.local_id.is_some() {
                    relevance
                        .credentials
                        .insert(selection.key(&source.launch_id));
                } else {
                    let mut reported = source
                        .report
                        .accounts
                        .iter()
                        .filter(|usage| usage.account.provider_id == selection.provider_id);
                    if let Some(usage) = reported.next()
                        && reported.next().is_none()
                        && (usage.account.account_id.is_none()
                            || provider_counts.get(selection.provider_id.as_str()) == Some(&1))
                    {
                        relevance
                            .credentials
                            .insert(usage.account.key(&source.launch_id));
                    }
                }
            }
        }
        Some(relevance)
    }
}

impl Relevance<'_> {
    fn matches(&self, key: UsageAccountKey<'_>) -> bool {
        self.credentials.contains(&key)
    }
}

struct SummaryReport<'a> {
    source: &'a UsageSource,
    usage: &'a AccountUsage,
    last_launch: &'a str,
    agents: usize,
    // The first canonical key anchors the section independently of report freshness.
    accounts: Accounts,
}

impl<'a> SummaryReport<'a> {
    fn include(
        &mut self,
        index: usize,
        source: &'a UsageSource,
        usage: &'a AccountUsage,
        now_ms: u64,
    ) {
        self.accounts.include(index);
        // Anonymous keys are sorted by provider, launch and native local ID.
        if self.agents == 0 || self.last_launch != source.launch_id {
            self.last_launch = &source.launch_id;
            self.agents += 1;
        }
        if observation_order(source, usage, None, now_ms)
            > observation_order(self.source, self.usage, None, now_ms)
        {
            self.source = source;
            self.usage = usage;
        }
    }
}

struct Accounts {
    first: usize,
    rest: Vec<usize>,
}

impl Accounts {
    fn new(first: usize) -> Self {
        Self {
            first,
            rest: Vec::new(),
        }
    }

    fn include(&mut self, index: usize) {
        if self.rest.last().copied().unwrap_or(self.first) != index {
            self.rest.push(index);
        }
    }

    fn relevant(&self, emphasis: &[bool]) -> bool {
        emphasis[self.first] || self.rest.iter().any(|&index| emphasis[index])
    }

    fn is_multiple(&self) -> bool {
        !self.rest.is_empty()
    }
}

struct GroupEmphasis {
    rows: Range<usize>,
    accounts: Accounts,
    live: bool,
}

#[derive(Default)]
struct Emphasis {
    groups: Vec<GroupEmphasis>,
    headings: Vec<(usize, usize)>,
}

impl Emphasis {
    fn clear(&mut self) {
        self.groups.clear();
        self.headings.clear();
    }

    fn heading(&mut self, row: usize) {
        self.headings.push((row, self.groups.len()));
    }

    fn apply(&self, rows: &mut [DisplayRow], accounts: &[bool]) -> bool {
        let mut headings = self.headings.iter().copied().peekable();
        let mut heading: Option<(usize, bool)> = None;
        let mut changed = false;
        let set = |flag: &mut bool, value| std::mem::replace(flag, value) != value;
        for (index, group) in self.groups.iter().enumerate() {
            if let Some((row, _)) = headings.next_if(|&(_, start)| start == index)
                && let Some((previous, relevant)) = heading.replace((row, false))
            {
                changed |= set(&mut rows[previous].deemphasized, !relevant);
            }
            let relevant = group.live && group.accounts.relevant(accounts);
            for row_index in group.rows.clone() {
                let row = &mut rows[row_index];
                if let Some(badge) = &mut row.badge {
                    changed |= set(
                        &mut badge.deemphasized,
                        !relevant && row.role != Role::Muted,
                    );
                }
                if heading.is_none_or(|(heading, _)| heading != row_index) {
                    let is_retired_metric = row.compact.is_some() && row.role == Role::Muted;
                    changed |= set(
                        &mut row.deemphasized,
                        group.live && !relevant && !is_retired_metric,
                    );
                }
            }
            if let Some((_, any_relevant)) = &mut heading {
                *any_relevant |= relevant;
            }
        }
        if let Some((row, relevant)) = heading {
            changed |= set(&mut rows[row].deemphasized, !relevant);
        }
        changed
    }
}

struct DetailReport<'a> {
    key: UsageAccountKey<'a>,
    accounts: Accounts,
    observations: Vec<(&'a UsageSource, &'a AccountUsage)>,
}

#[derive(PartialEq, Eq, Hash)]
enum DetailFacts<'a> {
    Allowances(Option<UsageAccountKey<'a>>, ReportKey<'a>),
    Unavailable(&'a str),
}

fn unavailable_reason(observation: &UsageObservation) -> Option<&str> {
    match observation {
        UsageObservation::Available { windows, .. } => {
            windows.is_empty().then_some("No reported windows")
        }
        UsageObservation::Unavailable { reason } => Some(reason),
    }
}

fn build_details<'a>(
    rows: &mut Vec<DisplayRow>,
    emphasis: &mut Emphasis,
    groups: Observations<'a>,
    provider_counts: &BTreeMap<&str, usize>,
    (icons, palette): (&AccountIcons, &crate::project_colors::ProjectPalette),
    (columns, thresholds): (u16, UsageThresholds),
    now_ms: u64,
) {
    let mut classes = HashMap::new();
    let mut reports = Vec::<DetailReport<'_>>::new();
    for (index, (key, observations)) in groups.into_iter().enumerate() {
        for (source, usage) in observations {
            let facts = unavailable_reason(&usage.observation).map_or_else(
                || {
                    let independent = key.account_id.is_some()
                        || source.opencode_workspace_id(&usage.account).is_some();
                    DetailFacts::Allowances(
                        independent.then_some(key),
                        ReportKey::new(usage, DeadlinePrecision::Exact),
                    )
                },
                DetailFacts::Unavailable,
            );
            let signature = (key.provider_id, source.live, facts);
            let class = *classes.entry(signature).or_insert_with(|| {
                let class = reports.len();
                reports.push(DetailReport {
                    key,
                    accounts: Accounts::new(index),
                    observations: Vec::new(),
                });
                class
            });
            let report = &mut reports[class];
            report.accounts.include(index);
            report.observations.push((source, usage));
        }
    }

    let mut provider = None;
    for report in reports {
        let (source, usage) = report.observations[0];
        let (name, brand) = provider_brand(usage);
        if provider != Some(report.key.provider_id) {
            emphasis.heading(rows.len());
            rows.push(DisplayRow::identified(brand, name, "", Role::Title));
            provider = Some(report.key.provider_id);
        }
        let start = rows.len();
        let launch_count = report
            .observations
            .iter()
            .map(|(source, _)| source.launch_id.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        let count = if launch_count == 1 {
            "1 agent".into()
        } else {
            format!("{launch_count} agents")
        };
        let role = if source.live { Role::Base } else { Role::Muted };
        let unavailable = unavailable_reason(&usage.observation);
        let label = if unavailable.is_some() {
            "Unavailable".into()
        } else if report.key.account_id.is_some() {
            account_label(usage).unwrap_or_else(|| "Account".into())
        } else if let Some(label) = account_label(usage) {
            format!("Unverified · {label}")
        } else {
            "Unverified".into()
        };
        let icon = if report.accounts.is_multiple() || unavailable.is_some() {
            brand
        } else {
            account_ink(
                brand,
                report.key,
                provider_counts[report.key.provider_id] > 1,
                icons,
                palette,
            )
        };
        rows.push(DisplayRow::identified(icon, label, count, role));
        if launch_count == 1 {
            let launch: String = source.launch_id.chars().take(8).collect();
            let local = (report.observations.len() == 1)
                .then_some(usage.account.local_id.as_deref())
                .flatten()
                .filter(|_| usage.account.claude_profile_id(source.harness).is_none());
            let local = local.map_or_else(String::new, clean);
            rows.push(DisplayRow::text(
                format!("Source {launch}"),
                local,
                Role::Muted,
            ));
        }

        let oldest = report
            .observations
            .iter()
            .map(|&(source, usage)| match &usage.observation {
                UsageObservation::Available { windows, .. } if !windows.is_empty() => windows
                    .iter()
                    .map(|window| observation_order(source, usage, Some(window), now_ms).0)
                    .min()
                    .expect("nonempty usage windows"),
                _ => observation_order(source, usage, None, now_ms).0,
            })
            .min()
            .expect("nonempty details cohort");
        let mut age = DisplayRow::text(
            if !source.live {
                "Stale"
            } else if report.observations.len() > 1
                || matches!(&usage.observation, UsageObservation::Available { windows, .. } if windows.len() > 1)
            {
                "Oldest sample"
            } else {
                "Updated"
            },
            "",
            Role::Muted,
        );
        age.clock = Some(Clock::Observation(oldest));
        rows.push(age);
        if let Some(reason) = unavailable {
            let reason = clean(reason);
            details::aligned(
                rows,
                "",
                &reason,
                columns,
                if source.live {
                    Role::Warning
                } else {
                    Role::Muted
                },
            );
            let accounts: BTreeSet<_> = report
                .observations
                .iter()
                .filter_map(|(_, usage)| account_label(usage))
                .collect();
            for label in accounts {
                details::aligned(rows, "", &label, columns, Role::Muted);
            }
        } else if let UsageObservation::Available { windows, .. } = &usage.observation {
            let mut ordered: Vec<_> = windows.iter().collect();
            ordered.sort_unstable_by_key(|window| window.id.as_str());
            for window in ordered {
                details::quota_rows(
                    rows,
                    window,
                    columns,
                    role,
                    severity(thresholds, source.live, window.used_fraction()),
                );
            }
        }
        emphasis.groups.push(GroupEmphasis {
            rows: start..rows.len(),
            accounts: report.accounts,
            live: source.live,
        });
    }
    if rows.is_empty() {
        rows.push(DisplayRow::text("No usage reported", "", Role::Muted));
    }
}

fn provider_brand(usage: &AccountUsage) -> (String, Icon<'static>) {
    let account = &usage.account;
    let (name, icon) = crate::branding::provider(&account.provider_id, &account.provider_name);
    let mut name = clean(name);
    if bkpr_tui_framework::text_width(name.trim()) == 0 {
        name = clean(&account.provider_id);
        if bkpr_tui_framework::text_width(name.trim()) == 0 {
            name = "Unknown provider".into();
        }
    }
    (name, icon)
}

fn account_label(usage: &AccountUsage) -> Option<String> {
    usage
        .account
        .account_label
        .as_deref()
        .or(usage.account.account_id.as_deref())
        .map(clean)
}

fn account_ink(
    mut icon: Icon<'static>,
    key: UsageAccountKey<'_>,
    multiple: bool,
    icons: &AccountIcons,
    palette: &crate::project_colors::ProjectPalette,
) -> Icon<'static> {
    if multiple {
        let (_, color) = palette.ink(Some(icons.slot(key)), ColorSource::Default);
        if color != ColorSource::Default {
            icon.color = Some(color);
        }
    }
    icon
}

fn severity(thresholds: UsageThresholds, live: bool, fraction: Option<f64>) -> Role {
    if !live {
        return Role::Muted;
    }
    match thresholds.classify(fraction) {
        Some(UsageSeverity::Normal) => Role::Success,
        Some(UsageSeverity::Warning) => Role::Warning,
        Some(UsageSeverity::Critical) => Role::Error,
        None => Role::Muted,
    }
}

fn observation_order<'a>(
    source: &'a UsageSource,
    usage: &AccountUsage,
    window: Option<&UsageWindow>,
    now_ms: u64,
) -> (u64, bool, &'a str) {
    let observed_at = window
        .and_then(|window| window.observed_at_ms)
        .unwrap_or_else(|| match &usage.observation {
            bkpr_protocol::usage::UsageObservation::Available { source_at_ms, .. } => {
                source_at_ms.unwrap_or(usage.observed_at_ms)
            }
            bkpr_protocol::usage::UsageObservation::Unavailable { .. } => usage.observed_at_ms,
        });
    source.freshness_key(if observed_at <= now_ms {
        observed_at
    } else {
        0
    })
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn window_caption(window: &UsageWindow) -> String {
    if matches!(window.unit, UsageUnit::Resets {}) {
        return "Resets".into();
    }
    if let Some(seconds) = window.duration_seconds.filter(|seconds| *seconds > 0) {
        let mut label = String::new();
        let mut remaining = seconds;
        for (size, unit) in [(86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")] {
            let count = remaining / size;
            if count > 0 {
                write!(&mut label, "{count}{unit}").expect("write to String");
                remaining %= size;
            }
        }
        return label;
    }
    match &window.unit {
        UsageUnit::Fraction {} => "Quota".into(),
        UsageUnit::Tokens {} => "Tokens".into(),
        UsageUnit::Requests {} => "Requests".into(),
        UsageUnit::Credits {} => "Credits".into(),
        UsageUnit::Resets {} => "Resets".into(),
        UsageUnit::Currency { code } => clean(code),
        UsageUnit::Other { label } => clean(label),
    }
}

fn compact_amount(window: &UsageWindow) -> String {
    let fraction = matches!(window.unit, UsageUnit::Fraction {});
    if matches!(window.unit, UsageUnit::Resets {}) {
        return window
            .remaining
            .filter(|value| value.is_finite())
            .map_or_else(
                || "?".into(),
                |value| {
                    if value.fract() == 0.0 {
                        format!("{value:.0}")
                    } else {
                        format!("{value:.2}")
                    }
                },
            );
    }
    if fraction && let Some(used) = window.used_fraction() {
        return format!("{:.0}%", used * 100.0);
    }
    let unit = match &window.unit {
        UsageUnit::Fraction {} => "%",
        UsageUnit::Tokens {} => "t",
        UsageUnit::Requests {} => "r",
        UsageUnit::Credits {} => "cr",
        UsageUnit::Resets {} => "resets",
        UsageUnit::Currency { code } => code,
        UsageUnit::Other { label } => label,
    };
    let number = |value: f64| {
        if fraction {
            format!("{:.0}", value * 100.0)
        } else if value.fract() == 0.0 {
            format!("{value:.0}")
        } else {
            format!("{value:.2}")
        }
    };
    let finite = |value: Option<f64>| value.filter(|value| value.is_finite());
    let unit = clean(unit);
    match (
        finite(window.used),
        finite(window.remaining),
        finite(window.limit),
    ) {
        (Some(used), _, Some(limit)) => format!("{}/{}{unit}", number(used), number(limit)),
        (Some(used), _, None) => format!("{}{unit}", number(used)),
        (None, Some(left), Some(limit)) => format!("{}/{}{unit} left", number(left), number(limit)),
        (None, Some(left), None) => format!("{}{unit} left", number(left)),
        (None, None, Some(limit)) => format!("{}{unit} max", number(limit)),
        _ => "?".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{HarnessKind, usage::*};

    fn source(launch: &str, account: Option<&str>, labels: &[&str]) -> UsageSource {
        UsageSource {
            launch_id: launch.into(),
            pane_id: launch.into(),
            harness: HarnessKind::Omp,
            observed_at_ms: 1000,
            live: true,
            report: UsageReport {
                version_requirement: None,
                sequence: 1,
                active: vec![UsageSelection {
                    provider_id: "anthropic".into(),
                    account_id: account.map(str::to_owned),
                    local_id: None,
                }],
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "anthropic".into(),
                        provider_name: "Anthropic".into(),
                        account_id: account.map(str::to_owned),
                        account_label: Some("Work".into()),
                        local_id: None,
                    },
                    observed_at_ms: 1000,
                    observation: UsageObservation::Available {
                        source_at_ms: None,
                        windows: labels
                            .iter()
                            .map(|label| UsageWindow {
                                id: (*label).into(),
                                label: (*label).into(),
                                unit: UsageUnit::Fraction {},
                                used: None,
                                remaining: Some(0.25),
                                limit: None,
                                resets_at_ms: Some(0),
                                duration_seconds: None,
                                notes: vec![],
                                limited: None,
                                next_expiry_at_ms: None,
                                observed_at_ms: None,
                            })
                            .collect(),
                    },
                }],
            },
        }
    }
    #[test]
    fn account_icon_slots_survive_reordering_retirement_and_provider_local_reuse() {
        let identities: Vec<_> = (0..500).map(|id| format!("opaque-{id:04}")).collect();
        let keys: Vec<_> = identities
            .iter()
            .map(|identity| UsageAccountKey {
                provider_id: "anthropic",
                account_id: Some(identity),
                launch_id: None,
                local_id: None,
            })
            .collect();
        let mut icons = AccountIcons::default();
        icons.reconcile(keys.iter().copied());
        let anchor = *keys.last().unwrap();
        let anchor_slot = icons.slot(anchor);
        icons.reconcile(keys.iter().rev().copied());
        assert_eq!(icons.slot(anchor), anchor_slot);
        icons.reconcile(std::iter::once(anchor));
        assert_eq!(icons.slot(anchor), anchor_slot);
        assert!(icons.entries.len() - icons.current <= 256);
        let newcomer = UsageAccountKey {
            provider_id: "anthropic",
            account_id: Some("new-native-account"),
            launch_id: None,
            local_id: None,
        };
        let other_provider = UsageAccountKey {
            provider_id: "openai",
            ..newcomer
        };
        icons.reconcile([anchor, newcomer, other_provider].into_iter());
        assert_eq!(icons.slot(anchor), anchor_slot);
        assert_ne!(icons.slot(anchor), icons.slot(newcomer));
        assert!(icons.entries.len() - icons.current <= 256);
        icons.reconcile(std::iter::empty());
        assert!(icons.entries.len() <= 256);
        icons.reconcile(std::iter::once(newcomer));
        assert!(icons.capacity() > icons.slot(newcomer));
    }

    #[test]
    fn legacy_unknown_or_future_source_clocks_do_not_mask_known_window_samples() {
        for invalid in [0, 125_001] {
            let mut first = source("first", Some("account"), &["5h"]);
            let mut second = source("second", Some("account"), &["5h"]);
            let UsageObservation::Available {
                source_at_ms,
                windows,
            } = &mut first.report.accounts[0].observation
            else {
                unreachable!()
            };
            *source_at_ms = Some(invalid);
            windows[0].used = Some(0.2);
            windows[0].remaining = None;
            let UsageObservation::Available { windows, .. } =
                &mut second.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].used = Some(0.4);
            windows[0].remaining = None;
            windows[0].observed_at_ms = Some(2_000);
            let mut state = State::default();
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![first, second],
            });
            state.rebuild_at(125_000, Instant::now());
            assert!(state.summary.iter().any(|row| row.value == "40%"));
        }
    }

    #[test]
    fn sparse_bucket_updates_keep_each_quantity_winner_age_source_and_deadline() {
        let now_ms = 125_000;
        for sample in [Some(1_000), Some(0), Some(now_ms + 1), None] {
            for reverse in [false, true] {
                for live in [false, true] {
                    let mut first = source("first", Some("account"), &["5h", "1d"]);
                    let mut second = source("second", Some("account"), &["5h"]);
                    first.report.accounts[0].observed_at_ms = 3_000;
                    second.report.accounts[0].observed_at_ms = 2_000;
                    let UsageObservation::Available {
                        source_at_ms,
                        windows,
                    } = &mut first.report.accounts[0].observation
                    else {
                        unreachable!()
                    };
                    *source_at_ms = Some(3_000);
                    windows[0].used = Some(0.2);
                    windows[0].remaining = None;
                    windows[0].duration_seconds = Some(18_000);
                    windows[0].observed_at_ms = sample;
                    windows[0].resets_at_ms = Some(400_000);
                    windows[1].used = Some(0.7);
                    windows[1].duration_seconds = Some(86_400);
                    windows[1].observed_at_ms = Some(3_000);
                    let UsageObservation::Available { windows, .. } =
                        &mut second.report.accounts[0].observation
                    else {
                        unreachable!()
                    };
                    windows[0].used = Some(0.4);
                    windows[0].remaining = None;
                    windows[0].duration_seconds = Some(18_000);
                    windows[0].observed_at_ms = Some(2_000);
                    windows[0].resets_at_ms = Some(500_000);
                    second.live = live;
                    let mut sources = vec![first, second];
                    if reverse {
                        sources.reverse();
                    }
                    let mut state = State::default();
                    state.focus(Some("first"));
                    state.update(UsageSnapshot {
                        instance_id: "one".into(),
                        revision: 1,
                        sources,
                    });
                    state.rebuild_at(now_ms, Instant::now());
                    let legacy = sample.is_none();
                    let row = state.summary.iter().find(|row| row.label == "5h").unwrap();
                    assert_eq!(row.value, if legacy { "20%" } else { "40%" });
                    assert!(
                        matches!(row.clock, Some(Clock::Reset(Some(at))) if at == if legacy { 400_000 } else { 500_000 })
                    );
                    assert_eq!(
                        row.role,
                        if legacy || live {
                            Role::Base
                        } else {
                            Role::Muted
                        }
                    );
                    assert!(!row.deemphasized);
                    let mut ages: Vec<_> = state
                        .rows
                        .iter()
                        .filter_map(|row| match row.clock {
                            Some(Clock::Observation(at)) => Some(at),
                            _ => None,
                        })
                        .collect();
                    ages.sort_unstable();
                    assert_eq!(
                        ages,
                        if legacy {
                            [2_000, 3_000]
                        } else {
                            [
                                sample.filter(|&sample| sample <= now_ms).unwrap_or(0),
                                2_000,
                            ]
                        }
                    );
                    assert!(state.summary.iter().any(|row| row.label == "1d"));
                }
            }
        }
    }

    #[test]
    fn explicit_unknown_and_future_sample_ages_do_not_fall_back_to_account_receipt() {
        for sample in [Some(0), Some(125_001), None] {
            let mut reported = source("first", Some("account"), &["5h"]);
            let UsageObservation::Available { windows, .. } =
                &mut reported.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].observed_at_ms = sample;
            let mut state = State::default();
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![reported],
            });
            state.rebuild_at(125_000, Instant::now());
            let age = state
                .rows
                .iter()
                .find(|row| matches!(row.clock, Some(Clock::Observation(_))))
                .unwrap();
            assert_eq!(
                age.value,
                if sample.is_none() {
                    "2m ago"
                } else {
                    "Age unknown"
                }
            );
        }
    }

    #[test]
    fn canonical_account_icon_hues_survive_focus_labels_reordering_and_single_account_restoration()
    {
        fn icon(state: &State, label: &str) -> Icon<'static> {
            state
                .summary
                .iter()
                .find(|row| row.label == label)
                .unwrap()
                .compact
                .as_ref()
                .unwrap()
                .icon
        }
        let mut a = source("launch-a", Some("opaque / A"), &["window-a"]);
        let mut b = source("launch-b", Some("opaque / B"), &["window-b"]);
        for (source, duration) in [(&mut a, 18_000), (&mut b, 604_800)] {
            let UsageObservation::Available { windows, .. } =
                &mut source.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].duration_seconds = Some(duration);
        }
        let snapshot = |sources| UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources,
        };
        let mut state = State::default();
        state.update(snapshot(vec![a.clone()]));
        let brand = icon(&state, "5h");
        assert_eq!(brand.color, Some(ColorSource::Rgb([217, 119, 87])));
        state.update(snapshot(vec![a.clone(), b.clone()]));
        let native_a = icon(&state, "5h");
        let native_b = icon(&state, "7d");
        assert_ne!(native_a.color, native_b.color);
        assert!(matches!(native_a.color, Some(ColorSource::Palette(_))));
        assert_eq!(native_a.glyph, native_b.glyph);
        let mut colors = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            foreground: Some([220, 220, 220]),
            background: Some([16, 16, 26]),
            ..Default::default()
        };
        colors.palette.insert(4, [137, 180, 250]);
        colors.palette.insert(5, [245, 194, 231]);
        state.update_icon_palette(&colors);
        let tinted_a = icon(&state, "5h").color;
        let tinted_b = icon(&state, "7d").color;
        assert!(matches!(tinted_a, Some(ColorSource::Rgb(_))));
        assert_ne!(tinted_a, tinted_b);
        for focus in [Some("launch-a"), Some("launch-b"), None] {
            state.focus(focus);
            assert_eq!(icon(&state, "5h").color, tinted_a);
            assert_eq!(icon(&state, "7d").color, tinted_b);
            let details: Vec<_> = state
                .rows
                .iter()
                .filter(|row| row.role != Role::Title)
                .filter_map(|row| row.leading_icon.map(|icon| icon.color))
                .collect();
            let summary: Vec<_> = state
                .summary
                .iter()
                .filter_map(|row| row.compact.as_ref().map(|compact| compact.icon.color))
                .collect();
            assert_eq!(details, summary);
            assert!(
                state
                    .summary
                    .iter()
                    .filter(|row| row.compact.is_some())
                    .all(|row| row.gauge_role == Role::Warning && row.value == "75%")
            );
        }
        let before = state.revision();
        state.update_icon_palette(&colors);
        assert_eq!(
            state.revision(),
            before,
            "unchanged palette must not repaint"
        );
        let mut reordered = snapshot(vec![b, a.clone()]);
        reordered.sources[0].report.accounts[0]
            .account
            .account_label = Some("Different label".into());
        state.update(reordered);
        assert_eq!(icon(&state, "5h").color, tinted_a);
        assert_eq!(icon(&state, "7d").color, tinted_b);
        let mut duplicate = a.clone();
        duplicate.launch_id = "other-launch".into();
        state.update(snapshot(vec![a, duplicate]));
        assert_eq!(
            icon(&state, "5h").color,
            brand.color,
            "duplicate canonical rows are one account"
        );
        let before = state.revision();
        colors.palette.insert(4, [255, 0, 0]);
        state.update_icon_palette(&colors);
        assert_eq!(
            state.revision(),
            before,
            "single-account palette stays dormant"
        );
        assert_eq!(icon(&state, "5h").color, brand.color);
    }

    #[test]
    fn metric_ink_keeps_brand_and_normal_quantities_separate_from_percentage_severity() {
        let mut reported = source("one", Some("a"), &["percent", "requests", "bank"]);
        let UsageObservation::Available { windows, .. } =
            &mut reported.report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].used = Some(0.84);
        windows[0].remaining = None;
        windows[1].unit = UsageUnit::Requests {};
        windows[1].used = Some(84.0);
        windows[1].remaining = None;
        windows[1].limit = Some(100.0);
        windows[2].unit = UsageUnit::Resets {};
        windows[2].used = None;
        windows[2].remaining = Some(3.0);
        windows[2].limit = None;
        windows[2].next_expiry_at_ms = Some(1_100_000);
        for window in windows.iter_mut() {
            window.duration_seconds = None;
        }
        for window in &mut windows[..2] {
            window.resets_at_ms = Some(1_100_000);
        }
        let mut state = State::default();
        state.focus(Some("one"));
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        });
        state.rebuild_at(1_000_000, Instant::now());
        let rows: Vec<_> = state.rows().collect();
        for (caption, expected_value, expected_gauge) in [
            ("Quota", Role::Error, Role::Error),
            ("Requests", Role::Base, Role::Error),
            ("Resets", Role::Base, Role::Muted),
        ] {
            let Row::Metric {
                icon,
                role,
                value_role,
                gauge_role,
                trailing_role,
                ..
            } = rows
                .iter()
                .find(|row| matches!(row, Row::Metric { label, .. } if *label == caption))
                .unwrap()
            else {
                unreachable!()
            };
            assert_eq!(icon.role, Role::Warning);
            assert_eq!(icon.color, Some(ColorSource::Rgb([217, 119, 87])));
            assert_eq!(*role, Role::Base);
            assert_eq!(*trailing_role, Role::Base);
            assert_eq!(*value_role, expected_value);
            assert_eq!(*gauge_role, expected_gauge);
        }
        let mut snapshot = state.snapshot.take().unwrap();
        let UsageObservation::Available { windows, .. } =
            &mut snapshot.sources[0].report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].used = None;
        windows[0].resets_at_ms = None;
        state.update(snapshot);
        assert!(state.rows().any(|row| matches!(
            row,
            Row::Metric {
                value: "?",
                trailing: "?",
                value_role: Role::Muted,
                trailing_role: Role::Muted,
                ..
            }
        )));
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources[0].live = false;
        state.update(snapshot);
        for row in state.rows() {
            if let Row::Metric {
                role,
                icon,
                value_role,
                gauge_role,
                trailing_role,
                ..
            } = row
            {
                assert_eq!(icon.role, Role::Warning);
                assert_eq!(icon.color, Some(ColorSource::Rgb([217, 119, 87])));
                assert_eq!(
                    (role, value_role, gauge_role, trailing_role),
                    (Role::Muted, Role::Muted, Role::Muted, Role::Muted)
                );
            }
        }
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources[0].report.accounts[0].account.provider_id = "openai-codex".into();
        snapshot.sources[0].report.active[0].provider_id = "openai-codex".into();
        state.update(snapshot);
        assert!(state.rows().any(|row| matches!(
            row,
            Row::Metric {
                label: "Resets",
                icon: Icon {
                    glyph: "\u{ec81}",
                    role: Role::Success,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn compact_windows_normalize_native_vocabulary_and_keep_complete_facts_in_details() {
        let mut reported = source(
            "one",
            Some("a"),
            &[
                "verbose five-hour provider label",
                "a different weekly model scope",
            ],
        );
        let UsageObservation::Available { windows, .. } =
            &mut reported.report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].duration_seconds = Some(18_000);
        windows[1].duration_seconds = Some(604_800);
        windows[1].limited = Some(true);
        windows[1].notes =
            vec!["Model-A and Model-B in organization research project nightly".into()];
        reported.live = false;
        let mut state = State::default();
        state.columns(20);
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        });
        assert_eq!(state.len(), 2);
        let mut captions = state
            .summary
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>();
        captions.sort_unstable();
        assert_eq!(captions, ["5h", "7d"]);
        assert!(
            state
                .summary
                .iter()
                .all(|row| row.value == "75%" && row.role == Role::Muted)
        );
        assert_eq!(
            state
                .summary
                .iter()
                .find(|row| row.label == "7d")
                .unwrap()
                .compact
                .as_ref()
                .unwrap()
                .state,
            "\u{f02da}\u{f033e}"
        );
        state.toggle_details();
        assert!(state.len() > 2);
        assert!(state.rows.iter().any(|row| row.label == "Stale"));
        assert!(state.rows.iter().any(|row| row.value == "Limited"));
        let text = state
            .rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("organization research"));
        assert!(text.contains("project nightly"));
        state.toggle_details();
        assert_eq!(state.len(), 2);
    }

    #[test]
    fn banked_inventory_preserves_positive_zero_unknown_and_elapsed_expiry_without_refill() {
        for (count, expiry) in [
            (Some(3.0), Some(1_120_000)),
            (Some(3.0), Some(900_000)),
            (Some(3.0), None),
            (Some(0.0), None),
            (None, None),
        ] {
            let mut reported = source("one", Some("a"), &["bank"]);
            reported.report.accounts[0].account.provider_id = "openai-codex".into();
            reported.report.active[0].provider_id = "openai-codex".into();
            let UsageObservation::Available { windows, .. } =
                &mut reported.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].unit = UsageUnit::Resets {};
            windows[0].remaining = count;
            windows[0].resets_at_ms = None;
            windows[0].next_expiry_at_ms = expiry;
            reported.report.validate().unwrap();
            let mut state = State::default();
            state.focus(Some("attended"));
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![source("attended", Some("claude"), &["5h"]), reported],
            });
            let now = Instant::now();
            state.rebuild_at(1_000_000, now);
            let index = state
                .summary
                .iter()
                .position(|row| row.label == "Resets")
                .unwrap();
            let row = &state.summary[index];
            let compact = row.compact.as_ref().unwrap();
            assert_eq!(compact.icon.glyph, "\u{ec81}");
            assert_eq!(row.role, Role::Base);
            assert_eq!(
                compact.value_role,
                if count.is_some() {
                    Role::Base
                } else {
                    Role::Muted
                }
            );
            assert_eq!(
                compact.trailing_role,
                if expiry.is_some() {
                    Role::Base
                } else {
                    Role::Muted
                }
            );
            assert_eq!(
                row.value,
                count.map_or_else(|| "?".into(), |count| format!("{count:.0}"))
            );
            assert_eq!(
                compact.trailing,
                match expiry {
                    Some(at) if at > 1_000_000 => "2m",
                    Some(_) => "past",
                    None => "?",
                }
            );
            assert!(state.rows.iter().any(|row| row.label == "Next expiry"
                && matches!(row.clock, Some(Clock::Expiry(at)) if at == expiry)));
            state.summary[index].refresh_time(2_000_000, now + Duration::from_secs(1000));
            assert_eq!(
                state.summary[index].value,
                count.map_or_else(|| "?".into(), |count| format!("{count:.0}"))
            );
        }
    }

    #[test]
    fn details_preserves_arbitrary_windows_and_names_accounts() {
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![source(
                "one",
                Some("a"),
                &["5h", "7d", "Opus", "provider bucket"],
            )],
        });
        assert!(state.rows.iter().any(|row| row.label == "Work"));
        for label in ["5h", "7d", "Opus", "provider bucket"] {
            assert!(
                state
                    .rows
                    .iter()
                    .any(|row| row.label == label && row.value == "25 % left")
            );
        }
        assert_eq!(
            state
                .rows
                .iter()
                .filter(|row| row.fraction.is_some())
                .map(|row| row.gauge_role)
                .collect::<Vec<_>>(),
            vec![Role::Warning; 4]
        );
        state.focus(Some("one"));
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.label == "5h" && row.role != Role::Muted)
        );
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources.push(source("two", Some("b"), &["weekly"]));
        state.update(snapshot);
        assert_eq!(
            state.rows.iter().filter(|row| row.label == "Work").count(),
            2
        );
    }

    #[test]
    fn summary_folds_reordered_anonymous_reports_around_an_outlier() {
        let now_ms = 1_000_000;
        for (provider, name) in [
            ("opencode-go", "A native display name"),
            ("anthropic", "Anthropic"),
        ] {
            let launches = ["older", "newer", "newest"];
            let sources = launches
                .into_iter()
                .enumerate()
                .map(|(index, launch)| {
                    let mut report = source(launch, None, &["5h", "7d"]);
                    report.harness = if provider == "anthropic" {
                        HarnessKind::Claude
                    } else {
                        HarnessKind::Omp
                    };
                    report.report.active[0].provider_id = provider.into();
                    let entry = &mut report.report.accounts[0];
                    entry.account.provider_id = provider.into();
                    entry.account.provider_name = name.into();
                    entry.account.account_label = None;
                    entry.observed_at_ms = now_ms - 3 + index as u64;
                    let UsageObservation::Available { windows, .. } = &mut entry.observation else {
                        unreachable!();
                    };
                    windows[0].resets_at_ms = Some(now_ms + 900_000 + index as u64);
                    windows[0].duration_seconds = Some(18_000);
                    if index == 1 {
                        windows.reverse();
                    }
                    if index == 0 {
                        let mut another = entry.clone();
                        another.account.local_id = Some("second-scope".into());
                        report.report.accounts.push(another);
                    }
                    report
                })
                .collect();
            let mut state = State::default();
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources,
            });
            state.rebuild_at(now_ms, Instant::now());
            assert!(
                state
                    .summary
                    .iter()
                    .any(|row| row.label == name && row.value == "3" && row.badge.is_some())
            );
            let summary: Vec<_> = state
                .summary
                .iter()
                .filter(|row| row.label == "5h")
                .collect();
            assert_eq!(summary.len(), 1);
            assert!(
                matches!(summary[0].clock, Some(Clock::Reset(Some(at))) if at == now_ms + 900_002)
            );
            for index in 0..3 {
                let timestamp = format!("1970-01-01 00:31:40.{index:03}");
                assert!(state.rows.iter().any(|row| row.value == timestamp));
            }
            assert_eq!(state.rows.iter().filter(|row| row.label == "5h").count(), 3);
            for different_reset in [false, true] {
                let mut snapshot = state.snapshot.as_ref().unwrap().clone();
                let UsageObservation::Available { windows, .. } =
                    &mut snapshot.sources[0].report.accounts[0].observation
                else {
                    unreachable!()
                };
                if different_reset {
                    windows[0].remaining = Some(0.25);
                    windows[0].resets_at_ms = Some(now_ms + 1_800_000);
                } else {
                    windows[0].remaining = Some(0.9);
                }
                state.update(snapshot);
                assert_eq!(
                    state.summary.iter().filter(|row| row.label == "5h").count(),
                    2
                );
                assert!(
                    state
                        .summary
                        .iter()
                        .any(|row| row.value == "3" && row.badge.is_some())
                );
                if !different_reset {
                    assert!(state.summary.iter().any(|row| row.value == "10%"));
                }
            }
        }
    }

    #[test]
    fn claude_details_show_source_without_exposing_profile_id() {
        for available in [true, false] {
            let mut profile = source("profile", None, &["five_hour"]);
            profile.harness = HarnessKind::Claude;
            let usage = &mut profile.report.accounts[0];
            usage.account.provider_id = "anthropic".into();
            usage.account.local_id = Some(format!("claude-profile:{}", "a".repeat(64)));
            if !available {
                usage.observation = UsageObservation::Unavailable {
                    reason: "No native reading".into(),
                };
            }
            let mut state = State::default();
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![profile],
            });
            state.rebuild_at(125_000, Instant::now());
            let source = state
                .rows
                .iter()
                .find(|row| row.label == "Source profile")
                .unwrap();
            assert!(source.value.is_empty());
            assert!(state.rows.iter().any(|row| {
                if available {
                    row.label == "five_hour"
                } else {
                    row.label == "Unavailable"
                }
            }));
        }
    }

    #[test]
    fn staggered_refresh_keeps_equivalent_group_anchored_and_shows_divergence() {
        let now_ms = 1_000_000;
        let mut sources = Vec::new();
        for (launch, amount, reset, observed) in [
            ("a", 0.25, 1_900_001, 999_100),
            ("b", 0.75, 1_900_002, 999_050),
            ("c", 0.25, 1_900_003, 999_000),
        ] {
            let mut source = source(launch, None, &["5h"]);
            let account = &mut source.report.accounts[0];
            account.observed_at_ms = observed;
            let UsageObservation::Available { windows, .. } = &mut account.observation else {
                unreachable!()
            };
            windows[0].remaining = Some(amount);
            windows[0].resets_at_ms = Some(reset);
            windows[0].duration_seconds = Some(18_000);
            sources.push(source);
        }
        let mut state = State::default();
        state.focus(Some("c"));
        let mut snapshot = UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources,
        };
        let project = |state: &mut State, snapshot: &UsageSnapshot| {
            state.update(snapshot.clone());
            state.rebuild_at(now_ms, Instant::now());
            state
                .summary
                .iter()
                .filter_map(|row| match row.clock {
                    Some(Clock::Reset(Some(at))) => Some((row.value.clone(), at)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            project(&mut state, &snapshot),
            [("75%".into(), 1_900_001), ("25%".into(), 1_900_002)]
        );
        let dimmed = |state: &State, percent: &str| {
            state
                .summary
                .iter()
                .find(|row| row.value == percent)
                .unwrap()
                .deemphasized
        };
        assert_eq!(state.len(), 4);
        assert!(!dimmed(&state, "75%"));
        assert!(dimmed(&state, "25%"));

        snapshot.revision += 1;
        snapshot.sources[2].report.accounts[0].observed_at_ms = 999_200;
        assert_eq!(
            project(&mut state, &snapshot),
            [("75%".into(), 1_900_003), ("25%".into(), 1_900_002)]
        );
        assert_eq!(state.len(), 4);

        snapshot.revision += 1;
        let UsageObservation::Available { windows, .. } =
            &mut snapshot.sources[2].report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].remaining = Some(0.5);
        assert_eq!(
            project(&mut state, &snapshot),
            [
                ("75%".into(), 1_900_001),
                ("25%".into(), 1_900_002),
                ("50%".into(), 1_900_003)
            ]
        );
        assert_eq!(state.len(), 7);
        assert!(dimmed(&state, "75%"));
        assert!(!dimmed(&state, "50%"));

        snapshot.revision += 1;
        let UsageObservation::Available { windows, .. } =
            &mut snapshot.sources[0].report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].remaining = Some(0.5);
        assert_eq!(
            project(&mut state, &snapshot),
            [("50%".into(), 1_900_003), ("25%".into(), 1_900_002)]
        );
        assert_eq!(state.len(), 4);
        assert!(!dimmed(&state, "50%"));
        assert!(dimmed(&state, "25%"));
    }

    #[test]
    fn details_counts_repeated_errors_and_distinguishes_retired_and_different_errors() {
        let error = |launch, account, reason: &str, live| {
            let mut source = source(launch, Some(account), &[]);
            source.live = live;
            source.report.accounts[0].account.account_label = Some(account.into());
            source.report.accounts[0].observation = UsageObservation::Unavailable {
                reason: reason.into(),
            };
            source
        };
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![
                error("one", "a", "Retry after renewal", true),
                error("two", "b", "Retry after renewal", true),
                error("three", "c", "Retry after renewal", false),
                error("four", "d", "No quota API", true),
            ],
        });
        state.toggle_details();
        let mut errors = Vec::new();
        let mut count = "";
        for row in state.rows() {
            if let Row::Text {
                label: "Unavailable",
                value,
                ..
            } = row
            {
                count = value;
            }
            if let Row::Text {
                value: reason @ ("Retry after renewal" | "No quota API"),
                role,
                ..
            } = row
            {
                errors.push((reason, count, role));
            }
        }
        assert_eq!(
            errors,
            [
                ("Retry after renewal", "2 agents", Role::Warning),
                ("Retry after renewal", "1 agent", Role::Muted),
                ("No quota API", "1 agent", Role::Warning),
            ]
        );
    }

    #[test]
    fn provider_headings_fall_back_to_visible_sanitized_labels() {
        let mut first = source("one", Some("first"), &["windows"]);
        first.report.accounts[0].account.provider_name = " \u{200e}".into();
        let mut second = source("two", Some("second"), &["windows"]);
        second.report.accounts[0].account.provider_id = "\u{200e}".into();
        second.report.accounts[0].account.provider_name = " ".into();
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second],
        });
        assert!(state.summary.iter().any(|row| row.label == "anthropic"));
        assert!(
            state
                .summary
                .iter()
                .any(|row| row.label == "Unknown provider")
        );
    }

    #[test]
    fn mixed_summary_labels_each_provider_before_its_metrics() {
        let claude = ["claude-one", "claude-two"].map(|launch| {
            let mut source = source(launch, None, &["five_hour"]);
            source.harness = HarnessKind::Claude;
            let UsageObservation::Available { windows, .. } =
                &mut source.report.accounts[0].observation
            else {
                unreachable!();
            };
            windows[0].duration_seconds = Some(18_000);
            source
        });
        let mut omp = source("omp", Some("codex-seat"), &["7d", "reset-credits"]);
        let codex = &mut omp.report.accounts[0];
        codex.account.provider_id = "openai-codex".into();
        codex.account.provider_name = "OpenAI Codex".into();
        let UsageObservation::Available { windows, .. } = &mut codex.observation else {
            unreachable!();
        };
        windows[0].duration_seconds = Some(604_800);
        windows[1].unit = UsageUnit::Resets {};
        windows[1].remaining = Some(1.0);
        let mut other = source("omp", None, &["rolling"]);
        other.report.accounts[0].account.provider_id = "opencode-go".into();
        other.report.accounts[0].account.provider_name = "opencode-go".into();
        omp.report.accounts.append(&mut other.report.accounts);
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: std::iter::once(omp).chain(claude).collect(),
        });
        let mut provider = "";
        let mut metrics = Vec::new();
        for row in state.rows() {
            match row {
                Row::Text { label, .. } => provider = label,
                Row::Metric { label, .. } => metrics.push((provider, label)),
                Row::Gauge { .. } => unreachable!(),
            }
        }
        assert_eq!(
            metrics,
            [
                ("Anthropic", "5h"),
                ("OpenAI Codex", "7d"),
                ("OpenAI Codex", "Resets"),
                ("OpenCode Go", "Quota"),
            ]
        );
    }

    #[test]
    fn unknown_accounts_never_merge_and_retired_sources_never_emphasize() {
        let mut state = State::default();
        let mut retired = source("old", None, &["5h"]);
        retired.live = false;
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![source("new", None, &["5h"]), retired],
        });
        state.focus(Some("old"));
        let mut rows = state.rows.iter().filter(|row| row.label == "5h");
        assert_eq!(rows.clone().count(), 2);
        assert!(rows.all(|row| row.deemphasized || row.role == Role::Muted));
        assert!(state.rows.iter().any(|row| row.label == "Stale"));
    }

    #[test]
    fn selection_only_reports_do_not_freshen_account_data_or_drop_other_windows() {
        let mut first = source("one", Some("a"), &["5h"]);
        let mut second = source("two", Some("a"), &["7d"]);
        first.observed_at_ms = 9_000_000;
        second.observed_at_ms = 1;
        first.report.accounts[0].observed_at_ms = 1_000;
        second.report.accounts[0].observed_at_ms = 2_000;
        first.report.accounts[0].account.local_id = Some("credential-a".into());
        second.report.accounts[0].account.local_id = Some("credential-b".into());
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second],
        });
        assert_eq!(
            state
                .rows
                .iter()
                .filter(|row| row.label.contains("Anthropic"))
                .count(),
            1
        );
        assert!(state.rows.iter().any(|row| row.label == "5h"));
        assert!(state.rows.iter().any(|row| row.label == "7d"));
        state.rebuild_at(125_000, Instant::now());
        let ages: Vec<_> = state
            .rows
            .iter()
            .filter_map(|row| match row.clock {
                Some(Clock::Observation(at)) if row.value == "2m ago" => Some(at),
                _ => None,
            })
            .collect();
        assert_eq!(ages, [1_000, 2_000]);
        state.unavailable("Disconnected");
        assert!(!state.rows.iter().any(|row| row.fraction.is_some()));
    }

    #[test]
    fn same_launch_unknown_credentials_keep_separate_windows_and_exact_emphasis() {
        let mut reported = source("one", None, &["5h"]);
        reported.report.accounts[0].account.local_id = Some("credential-a".into());
        reported.report.accounts[0].account.account_label = None;
        reported.report.active[0].local_id = Some("credential-a".into());
        let mut second = reported.report.accounts[0].clone();
        second.account.local_id = Some("credential-b".into());
        let UsageObservation::Available { windows, .. } = &mut second.observation else {
            unreachable!()
        };
        windows[0].remaining = Some(0.5);
        reported.report.accounts.push(second);
        let mut state = State::default();
        state.focus(Some("one"));
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        });
        let rows: Vec<_> = state
            .summary
            .iter()
            .filter(|row| row.fraction.is_some())
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().any(|row| row.value == "75%"
                && row.gauge_role == Role::Warning
                && !row.deemphasized)
        );
        assert!(
            rows.iter().any(|row| row.value == "50%"
                && row.gauge_role == Role::Warning
                && row.deemphasized)
        );
        assert!(rows.iter().all(|row| row.role == Role::Base));
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources[0].report.active[0].local_id = None;
        state.update(snapshot);
        assert!(
            state
                .summary
                .iter()
                .filter(|row| row.fraction.is_some())
                .all(|row| row.gauge_role == Role::Warning && row.deemphasized)
        );
    }

    #[test]
    fn matching_opencode_member_reports_keep_separate_rows_and_launch_focus() {
        for provider in ["opencode", "opencode-go"] {
            let member = |launch| {
                let mut source = source(launch, None, &["Allowance"]);
                source.harness = HarnessKind::Opencode;
                let account = &mut source.report.accounts[0].account;
                account.provider_id = provider.into();
                account.local_id = Some("shared-workspace".into());
                let selection = &mut source.report.active[0];
                selection.provider_id = provider.into();
                selection.local_id = account.local_id.clone();
                source
            };
            let mut state = State::default();
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![member("first"), member("second")],
            });
            for (launch, expected) in [("first", [false, true]), ("second", [true, false])] {
                state.focus(Some(launch));
                let summary: Vec<_> = state
                    .summary
                    .iter()
                    .filter(|row| row.value == "75%")
                    .map(|row| row.deemphasized)
                    .collect();
                let details: Vec<_> = state
                    .rows
                    .iter()
                    .filter(|row| row.label == "Allowance")
                    .map(|row| row.deemphasized)
                    .collect();
                assert_eq!(summary, expected, "{provider} Summary");
                assert_eq!(details, expected, "{provider} Details");
            }
        }
    }

    #[test]
    fn matching_anonymous_reports_keep_one_summary_across_focus_changes() {
        let mut first = source("one", None, &["5h"]);
        first.report.accounts[0].account.local_id = Some("same-local-id".into());
        first.report.active[0].local_id = Some("same-local-id".into());
        let mut second = first.clone();
        second.launch_id = "two".into();
        second.pane_id = "two".into();
        let mut state = State::default();
        state.focus(Some("one"));
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second],
        });
        let content = |state: &State| {
            [&state.summary, &state.rows].map(|rows| {
                rows.iter()
                    .map(|row| (row.label.clone(), row.value.clone()))
                    .collect::<Vec<_>>()
            })
        };
        let before = content(&state);
        assert_eq!(state.summary.len(), 2);
        assert_eq!(state.summary[0].value, "2");
        assert_eq!(state.summary[0].badge.unwrap().glyph, AGENT_ICON);
        assert!(!state.summary[1].deemphasized);
        assert!(state.rows.iter().any(|row| row.value == "2 agents"));
        let revision = state.revision();
        state.focus(Some("two"));
        assert_eq!(state.revision(), revision);
        for (focus, dimmed) in [(Some("two"), false), (None, true), (Some("one"), false)] {
            state.focus(focus);
            assert_eq!(content(&state), before);
            assert!(state.summary.iter().all(|row| row.deemphasized == dimmed));
            assert_eq!(state.summary[0].badge.unwrap().deemphasized, dimmed);
            assert!(state.rows.iter().all(|row| row.deemphasized == dimmed));
        }
    }

    #[test]
    fn shared_heading_uses_provider_emphasis_not_the_folded_badges_scope() {
        for live in [true, false] {
            let mut a = source("a", None, &["5h"]);
            let mut b = source("b", None, &["5h"]);
            a.live = live;
            b.live = live;
            let c = source("c", None, &["7d"]);
            let mut state = State::default();
            state.focus(Some("c"));
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![a, b, c],
            });
            let title = &state.summary[0];
            assert_eq!(title.label, "Anthropic");
            assert_eq!(title.role, Role::Base);
            assert!(!title.deemphasized);
            assert!(title.badge.unwrap().deemphasized);
            assert!(state.summary[1].deemphasized || state.summary[1].role == Role::Muted);
        }
    }

    #[test]
    fn unrelated_focus_dims_live_caption_without_dimming_retired_metrics_twice() {
        for labels in [&["5h"][..], &["5h", "7d"][..]] {
            let mut live = source("a", Some("account"), labels);
            live.report.accounts[0].account.account_label = Some("Live caption".into());
            live.report.accounts[0].observed_at_ms = 3_000;
            let UsageObservation::Available { windows, .. } =
                &mut live.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].observed_at_ms = Some(1_000);
            windows[0].duration_seconds = Some(18_000);
            if let Some(window) = windows.get_mut(1) {
                window.duration_seconds = Some(604_800);
            }
            let mut retired = source("b", Some("account"), &["5h"]);
            retired.report.accounts[0].observed_at_ms = 2_000;
            retired.live = false;
            let UsageObservation::Available { windows, .. } =
                &mut retired.report.accounts[0].observation
            else {
                unreachable!()
            };
            windows[0].duration_seconds = Some(18_000);
            let mut state = State::default();
            state.focus(Some("a"));
            state.update(UsageSnapshot {
                instance_id: "one".into(),
                revision: 1,
                sources: vec![live, retired, source("c", Some("other"), &["Quota"])],
            });
            state.focus(Some("c"));
            let row = |label| state.summary.iter().find(|row| row.label == label).unwrap();
            assert!(row("Live caption").deemphasized);
            assert_eq!(row("5h").role, Role::Muted);
            assert!(!row("5h").deemphasized);
            if labels.len() == 2 {
                assert!(row("7d").deemphasized);
            }
        }
    }

    #[test]
    fn native_debt_and_zero_capacity_remain_visible_without_a_fabricated_ratio() {
        let mut window = UsageWindow {
            id: "credits".into(),
            label: "Credits".into(),
            unit: UsageUnit::Credits {},
            used: None,
            remaining: Some(-5.0),
            limit: Some(0.0),
            resets_at_ms: None,
            duration_seconds: None,
            notes: vec![],
            limited: None,
            next_expiry_at_ms: None,
            observed_at_ms: None,
        };
        let mut rows = Vec::new();
        details::quota_rows(&mut rows, &window, 30, Role::Base, Role::Muted);
        assert!(rows.iter().any(|row| row.value == "-5/0 credits left"));
        assert_eq!(window.used_fraction(), None);
        window.limit = Some(10.0);
        rows.clear();
        details::quota_rows(&mut rows, &window, 30, Role::Base, Role::Muted);
        assert!(rows.iter().any(|row| row.value == "-5/10 credits left"));
        assert_eq!(window.used_fraction(), Some(1.5));
    }

    #[test]
    fn used_fraction_thresholds_select_semantic_ink_and_accept_caller_policy() {
        let mut reported = source("one", Some("a"), &["low", "warning", "critical", "overage"]);
        let UsageObservation::Available { windows, .. } =
            &mut reported.report.accounts[0].observation
        else {
            unreachable!()
        };
        for (window, used) in windows.iter_mut().zip([0.499, 0.5, 0.8, 1.5]) {
            window.used = Some(used);
            window.remaining = None;
        }
        let snapshot = UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        };
        let mut state = State::default();
        state.focus(Some("one"));
        state.update(snapshot.clone());
        for (fraction, role) in [
            (0.499, Role::Success),
            (0.5, Role::Warning),
            (0.8, Role::Error),
            (1.5, Role::Error),
        ] {
            assert!(
                state
                    .summary
                    .iter()
                    .any(|row| row.fraction == Some(fraction)
                        && row.gauge_role == role
                        && row.compact.as_ref().unwrap().value_role == role)
            );
        }
        let mut custom = State::new(UsageThresholds::new(0.6, 0.9).unwrap());
        custom.focus(Some("one"));
        custom.update(snapshot);
        assert!(
            custom
                .summary
                .iter()
                .any(|row| row.fraction == Some(0.5) && row.gauge_role == Role::Success)
        );
        assert!(
            custom
                .summary
                .iter()
                .any(|row| row.fraction == Some(0.8) && row.gauge_role == Role::Warning)
        );
    }

    #[test]
    fn countdowns_refresh_only_due_visible_rows_and_never_renew_allowance() {
        let now_ms = 1_000_000;
        let now = Instant::now();
        let mut reported = source("one", Some("a"), &["first", "second"]);
        reported.report.accounts[0].observed_at_ms = now_ms;
        let UsageObservation::Available { windows, .. } =
            &mut reported.report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].resets_at_ms = Some(now_ms + 65_000);
        windows[1].resets_at_ms = Some(now_ms + 20_000);
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        });
        state.rebuild_at(now_ms, now);
        let popup = bkpr_tui_framework::popup::Layout::new(bkpr_tui_framework::Rect {
            x: 0,
            y: 0,
            width: 32,
            height: bkpr_tui_framework::popup::Layout::height(1),
        })
        .unwrap();
        let fit = |state: &State| Layout::new(popup, state.len(), state.viewport());
        let layout = fit(&state);
        let revision = state.revision();
        state.tick(layout, now);
        assert_eq!(state.revision(), revision);
        assert!((1..=65_000).contains(&state.timeout(100_000, layout, now)));
        state.tick_at(layout, now + Duration::from_secs(70), now_ms + 70_000);
        assert_eq!(state.summary[0].compact.as_ref().unwrap().trailing, "due");
        assert_eq!(state.summary[1].compact.as_ref().unwrap().trailing, "<1m");
        assert_eq!(state.summary[0].value, "75%");
        assert_eq!(
            state.timeout(1000, layout, now + Duration::from_secs(70)),
            1000
        );
        state.scroll(Scroll::Last, layout);
        state.tick_at(fit(&state), now + Duration::from_secs(70), now_ms + 70_000);
        assert!(
            state
                .summary
                .iter()
                .all(|row| row.compact.as_ref().unwrap().trailing == "due")
        );
    }

    #[test]
    fn native_scope_notes_reflow_without_losing_meaning_or_inventing_consumption() {
        let note = "Combined allowance for Model-A Model-B Model-C in organization research project nightly tier business";
        let mut reported = source("one", Some("a"), &["Scoped", "Capacity only"]);
        let UsageObservation::Available { windows, .. } =
            &mut reported.report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].used = Some(0.25);
        windows[0].remaining = None;
        windows[0].limited = Some(true);
        windows[0].notes.push(note.into());
        windows[1].unit = UsageUnit::Requests {};
        windows[1].used = None;
        windows[1].remaining = None;
        windows[1].limit = Some(1000.0);
        windows[1].limited = Some(false);
        let mut state = State::default();
        state.focus(Some("one"));
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![reported],
        });
        for width in [18, 8] {
            state.columns(width);
            let start = state
                .rows
                .iter()
                .position(|row| row.label == "Scoped")
                .unwrap();
            let notes: Vec<_> = state.rows[start..]
                .iter()
                .filter(|row| {
                    row.value.is_empty() && row.clock.is_none() && row.role == Role::Muted
                })
                .map(|row| row.label.as_str())
                .collect();
            assert!(
                notes
                    .join(" ")
                    .split_whitespace()
                    .collect::<String>()
                    .contains(&note.split_whitespace().collect::<String>())
            );
            assert!(
                notes
                    .iter()
                    .all(|line| bkpr_tui_framework::text_width(line) <= usize::from(width))
            );
            assert_eq!(state.rows[start].role, Role::Base);
            assert!(
                state
                    .rows
                    .iter()
                    .any(|row| row.value == "Limited" && row.role == Role::Base)
            );
            let values = state
                .rows
                .iter()
                .filter(|row| row.role == Role::Base && !row.value.is_empty())
                .map(|row| row.value.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                values
                    .split_whitespace()
                    .collect::<String>()
                    .contains("1000requestslimit")
            );
            assert!(values.contains("Not limited"));
        }
    }
    #[test]
    fn newer_retired_observation_wins_over_older_live_data_but_live_wins_a_time_tie() {
        let mut live = source("live", Some("a"), &["5h"]);
        live.observed_at_ms = 900_000;
        live.report.accounts[0].observed_at_ms = 900_000;
        live.report.accounts[0].account.account_label = Some("Older native observation".into());
        let UsageObservation::Available {
            source_at_ms,
            windows,
        } = &mut live.report.accounts[0].observation
        else {
            unreachable!()
        };
        *source_at_ms = Some(1000);
        windows[0].remaining = Some(0.8);
        let mut retired = live.clone();
        retired.launch_id = "retired".into();
        retired.pane_id = "retired".into();
        retired.live = false;
        retired.observed_at_ms = 20_000;
        retired.report.accounts[0].observed_at_ms = 20_000;
        retired.report.accounts[0].account.account_label = Some("Newer native observation".into());
        let UsageObservation::Available {
            source_at_ms,
            windows,
        } = &mut retired.report.accounts[0].observation
        else {
            unreachable!()
        };
        *source_at_ms = Some(6000);
        windows[0].remaining = Some(0.2);
        let mut state = State::default();
        state.focus(Some("live"));
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![live, retired, source("other", Some("b"), &["Other bucket"])],
        });
        let row = state.summary.iter().find(|row| row.value == "80%").unwrap();
        assert_eq!(row.role, Role::Muted);
        assert!(state.rows.iter().any(|row| row.label == "Stale"));
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.label == "Newer native observation" && row.role == Role::Muted)
        );
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.label == "Older native observation" && row.role == Role::Base)
        );
        let mut snapshot = state.snapshot.take().unwrap();
        let UsageObservation::Available { source_at_ms, .. } =
            &mut snapshot.sources[1].report.accounts[0].observation
        else {
            unreachable!()
        };
        *source_at_ms = Some(1000);
        state.update(snapshot);
        let row = state.summary.iter().find(|row| row.value == "20%").unwrap();
        assert_eq!(row.role, Role::Base);
        assert!(state.rows.iter().any(|row| row.label == "Stale"));
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.label == "Older native observation")
        );
    }
    #[test]
    fn pane_scope_follows_reported_credentials_without_guessing_an_ambiguous_account() {
        let first = source("one", Some("a"), &["Anthropic A"]);
        let second = source("two", Some("b"), &["Anthropic B"]);
        let mut openai = source("openai", Some("c"), &["OpenAI bucket"]);
        openai.report.accounts[0].account.provider_id = "openai".into();
        openai.report.accounts[0].account.provider_name = "OpenAI".into();
        openai.report.active[0].provider_id = "openai".into();
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second, openai],
        });
        let roles = |state: &State| {
            state
                .summary
                .iter()
                .filter(|row| row.compact.is_some())
                .map(|row| (row.gauge_role, row.deemphasized))
                .collect::<Vec<_>>()
        };
        assert_eq!(roles(&state), [(Role::Warning, false); 3]);
        for focus in [None, Some("shell")] {
            state.focus(focus);
            assert_eq!(roles(&state), [(Role::Warning, true); 3]);
        }
        state.focus(Some("one"));
        assert_eq!(
            roles(&state),
            [
                (Role::Warning, false),
                (Role::Warning, true),
                (Role::Warning, true)
            ]
        );
        for rows in [&state.summary, &state.rows] {
            let headings: Vec<_> = rows
                .iter()
                .filter(|row| matches!(row.label.as_str(), "Anthropic" | "OpenAI"))
                .map(|row| (row.label.as_str(), row.deemphasized))
                .collect();
            assert_eq!(headings, [("Anthropic", false), ("OpenAI", true)]);
        }
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources[0].report.active[0].account_id = None;
        state.update(snapshot);
        assert_eq!(
            roles(&state),
            [
                (Role::Warning, true),
                (Role::Warning, true),
                (Role::Warning, true)
            ]
        );
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources[0].report.active.clear();
        snapshot.sources[1].live = false;
        state.update(snapshot);
        assert_eq!(
            roles(&state),
            [
                (Role::Warning, false),
                (Role::Muted, false),
                (Role::Warning, true)
            ]
        );
    }

    #[test]
    fn workspace_scope_follows_running_panes_and_preserves_exact_pane_scope() {
        let mut first = source("first", None, &["first"]);
        first.report.accounts[0].account.account_label = None;
        let second = source("second", Some("work"), &["second"]);
        let mut third = source("third", Some("other"), &["third"]);
        third.report.accounts[0].account.provider_id = "company".into();
        third.report.active[0].provider_id = "company".into();
        let mut selector = source("selector", None, &[]);
        selector.pane_id = "first".into();
        selector.report.active[0].provider_id = "company".into();
        selector.report.accounts.clear();
        let mut unrelated = source("unrelated", None, &["unrelated"]);
        unrelated.report.accounts[0].account.account_label = None;
        let retired = UsageSource {
            launch_id: "retired".into(),
            live: false,
            ..source("first", Some("old"), &["retired"])
        };
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second, third, unrelated, retired, selector],
        });
        let mut registry = RegistrySnapshot {
            revision: 1,
            workspaces: Vec::new(),
            panes: [
                ("first", "work"),
                ("second", "work"),
                ("third", "other"),
                ("unrelated", "other"),
            ]
            .map(|(id, workspace)| bkpr_protocol::PaneInfo {
                id: id.into(),
                workspace_id: Some(workspace.into()),
                window_id: Some(format!("window-{id}")),
                title: id.into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: "/".into(),
                foreground_cwd: None,
                harness: None,
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: None,
                home: "/".into(),
                isolated_environment: true,
            })
            .into(),
            graphical_panes: Vec::new(),
        };
        let bright = |state: &State| {
            state
                .rows
                .iter()
                .filter(|row| {
                    row.value == "25 % left" && row.role == Role::Base && !row.deemphasized
                })
                .map(|row| row.label.clone())
                .collect::<BTreeSet<_>>()
        };
        state.focus_workspace("work", &registry);
        assert_eq!(
            bright(&state),
            BTreeSet::from(["first".into(), "second".into()])
        );
        let revision = state.revision();
        registry.revision += 1;
        state.focus_workspace("work", &registry);
        assert_eq!(state.revision(), revision);
        let mut shell = registry.panes[0].clone();
        shell.id = "shell".into();
        registry.panes.push(shell);
        registry.revision += 1;
        state.focus_workspace("work", &registry);
        assert_eq!(state.revision(), revision);

        let mut snapshot = state.snapshot.take().unwrap();
        snapshot
            .sources
            .push(source("shell", Some("shell-account"), &["shell"]));
        state.update(snapshot);
        assert!(bright(&state).contains("shell"));

        state.focus(Some("first"));
        assert_eq!(bright(&state), BTreeSet::from(["first".into()]));
        state.focus_workspace("other", &registry);
        assert_eq!(
            bright(&state),
            BTreeSet::from(["third".into(), "unrelated".into()])
        );
        registry.panes[2].status = PaneStatus::Exited;
        registry.revision += 1;
        state.focus_workspace("other", &registry);
        assert_eq!(bright(&state), BTreeSet::from(["unrelated".into()]));
    }

    #[test]
    fn version_warning_claims_survive_reconnect_and_reset_with_the_service() {
        let mut live = source("live", Some("a"), &[]);
        live.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: None,
            minimum_version: "9.0.0".into(),
        });
        let mut retired = live.clone();
        retired.launch_id = "retired".into();
        retired.live = false;
        let mut snapshot = UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![retired, live],
        };
        let mut state = State::default();
        state.update(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "live");
        assert!(state.next_version_warning().is_none());
        state.update(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        state.unavailable("Observer disconnected; upgrade text is not a typed requirement");
        assert!(state.next_version_warning().is_none());
        state.update(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        snapshot.sources[0].live = true;
        state.update(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "retired");
        assert!(state.next_version_warning().is_none());
        for source in &mut snapshot.sources {
            source.live = false;
        }
        state.update(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        for source in &mut snapshot.sources {
            source.live = true;
        }
        state.update(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        snapshot.instance_id = "replacement".into();
        state.update(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "retired");
        assert_eq!(state.next_version_warning().unwrap().launch_id, "live");
        assert!(state.next_version_warning().is_none());
        snapshot.sources.clear();
        state.update(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        let mut replacement = source("new-launch", Some("a"), &[]);
        replacement.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: Some("0.1.0".into()),
            minimum_version: "9.0.0".into(),
        });
        snapshot.sources.push(replacement);
        state.update(snapshot);
        assert_eq!(
            state.next_version_warning().unwrap().launch_id,
            "new-launch"
        );
        assert!(state.next_version_warning().is_none());
    }
}
