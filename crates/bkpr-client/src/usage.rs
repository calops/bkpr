//! Cached presentation of the daemon's curated usage revision.
mod details;

use crate::metadata::clean;
use bkpr_protocol::{
    ColorSource, PaneStatus, RegistrySnapshot,
    usage::{
        AccountUsage, UsageAccountKey, UsageGroupKind, UsageObservation, UsageSeverity,
        UsageSource, UsageThresholds, UsageUnit, UsageView, UsageWindow, time::RelativeTime,
    },
};
use bkpr_tui_framework::{
    Role,
    metric_card::{Badge, Icon, Layout, Row, Scroll, Viewport},
};
use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::RandomState},
    fmt::Write,
    hash::BuildHasher,
    ops::Range,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Overlay identity for the shared sidebar usage popup.
pub(crate) const SURFACE_ID: &str = "ui:usage";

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
    snapshot: Option<UsageView>,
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
    pub(crate) fn update(&mut self, snapshot: UsageView) {
        if self.instance_id.as_deref() != Some(snapshot.instance_id.as_str()) {
            self.instance_id = Some(snapshot.instance_id.clone());
            self.viewport = Viewport::default();
            self.warned_versions.clear();
        }
        self.warning_epoch = self.warning_epoch.wrapping_add(1);
        let epoch = self.warning_epoch;
        if !self.warned_versions.is_empty() {
            for source in snapshot.sources.iter() {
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
        let key = |index: u16| {
            let (source, usage) = snapshot.report(snapshot.accounts[usize::from(index)]);
            usage.account.curated_key(source.harness, &source.launch_id)
        };
        if self.icons_dirty {
            let was_disambiguating = self.disambiguating_icons;
            self.disambiguating_icons = snapshot
                .providers
                .iter()
                .any(|provider| provider.multiple_accounts);
            if self.disambiguating_icons {
                self.account_icons.reconcile(
                    snapshot
                        .providers
                        .iter()
                        .filter(|provider| provider.multiple_accounts)
                        .flat_map(|provider| &provider.summary)
                        .flat_map(|group| group.accounts.iter().copied())
                        .map(key),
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
        let unscoped = matches!(self.focus, Focus::Unscoped);
        self.emphasis.clear();
        self.emphasis.resize(snapshot.accounts.len(), unscoped);
        if !unscoped {
            for (source, focus) in snapshot.sources.iter().zip(&snapshot.focus) {
                if self.focus.includes(source) {
                    for &account in focus {
                        self.emphasis[usize::from(account)] = true;
                    }
                }
            }
        }
        if !rebuild_rows {
            if self.apply_emphasis() {
                self.revision = self.revision.wrapping_add(1);
            }
            return;
        }

        self.summary_emphasis.clear();
        self.details_emphasis.clear();

        self.summary.clear();
        for provider in &snapshot.providers {
            let multiple = provider.multiple_accounts;
            for (index, group) in provider.summary.iter().enumerate() {
                let (source, usage) = snapshot.report(group.selected);
                let (name, brand) = provider_brand(usage);
                let folded = group.agents > 1 && group.accounts.len() > 1;
                let icon = if folded {
                    brand
                } else {
                    account_ink(
                        brand,
                        key(group.accounts[0]),
                        multiple,
                        &self.account_icons,
                        &self.icon_palette,
                    )
                };
                let role = if source.live { Role::Base } else { Role::Muted };
                let profile = group.kind == UsageGroupKind::LocalProfile;
                let local_id = omp_observation_id(source, usage);
                let starts_provider = index == 0;
                let start = self.summary.len();
                let shared = group.agents > 1;
                // A lone folded group is identified by its provider heading.
                let identified = multiple && !(folded && provider.summary.len() == 1);
                if starts_provider && (multiple || shared || snapshot.providers.len() > 1) {
                    self.summary_emphasis.heading(start);
                    self.summary.push(DisplayRow::text(&name, "", Role::Base));
                }
                if identified {
                    self.summary.push(DisplayRow::text(
                        if profile {
                            "Local profile".into()
                        } else if folded {
                            "Unverified".into()
                        } else {
                            account_label(usage).unwrap_or_else(|| "Unverified report".into())
                        },
                        local_id.map_or_else(String::new, clean),
                        role,
                    ));
                }
                if shared && let Some(row) = self.summary.last_mut() {
                    row.value = group.agents.to_string();
                    row.badge = Some(Badge {
                        glyph: AGENT_ICON,
                        deemphasized: false,
                    });
                }
                let mut live = self.summary.len() > start && source.live;
                if group.windows.is_empty() {
                    live |= source.live;
                    self.summary
                        .push(DisplayRow::identified(icon, "Unavailable", "", Role::Muted));
                }
                for &reference in &group.windows {
                    let (source, _, window) = snapshot.window(reference);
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
                        } else if matches!(window.unit, UsageUnit::Fraction {})
                            && fraction.is_some()
                        {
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
                    accounts: group.accounts.clone(),
                    live,
                });
            }
        }
        if self.summary.is_empty() {
            self.summary
                .push(DisplayRow::text("No usage reported", "", Role::Muted));
        }
        self.rows.clear();
        build_details(
            &mut self.rows,
            &mut self.details_emphasis,
            snapshot,
            (&self.account_icons, &self.icon_palette),
            (self.columns, self.thresholds),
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

impl Focus {
    fn includes(&self, source: &UsageSource) -> bool {
        source.live
            && match self {
                Self::Unscoped => true,
                Self::Pane(launch) => launch.as_deref() == Some(&source.launch_id),
                Self::Workspace { panes, .. } => panes.contains(&source.pane_id),
            }
    }
}

struct GroupEmphasis {
    rows: Range<usize>,
    accounts: Vec<u16>,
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
            let relevant = group.live
                && group
                    .accounts
                    .iter()
                    .any(|&index| accounts[usize::from(index)]);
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

fn unavailable_reason(observation: &UsageObservation) -> Option<&str> {
    match observation {
        UsageObservation::Available { windows, .. } => {
            windows.is_empty().then_some("No reported windows")
        }
        UsageObservation::Unavailable { reason } => Some(reason),
    }
}

fn build_details(
    rows: &mut Vec<DisplayRow>,
    emphasis: &mut Emphasis,
    snapshot: &UsageView,
    (icons, palette): (&AccountIcons, &crate::project_colors::ProjectPalette),
    (columns, thresholds): (u16, UsageThresholds),
) {
    for provider in &snapshot.providers {
        for (index, report) in provider.details.iter().enumerate() {
            let (source, usage) = snapshot.report(report.reports[0]);
            let (name, brand) = provider_brand(usage);
            if index == 0 {
                emphasis.heading(rows.len());
                rows.push(DisplayRow::identified(brand, name, "", Role::Title));
            }
            let start = rows.len();
            let launch_count = report.agents;
            let count = if launch_count == 1 {
                "1 agent".into()
            } else {
                format!("{launch_count} agents")
            };
            let role = if source.live { Role::Base } else { Role::Muted };
            let unavailable = unavailable_reason(&usage.observation);
            let kind = UsageGroupKind::from_account(source.harness, &usage.account);
            let label = if unavailable.is_some() {
                "Unavailable".into()
            } else if kind == UsageGroupKind::Account {
                account_label(usage).unwrap_or_else(|| "Account".into())
            } else if kind == UsageGroupKind::LocalProfile {
                "Local profile".into()
            } else if let Some(label) = account_label(usage) {
                format!("Unverified · {label}")
            } else {
                "Unverified".into()
            };
            let icon = if report.accounts.len() > 1 || unavailable.is_some() {
                brand
            } else {
                let (anchor, observation) =
                    snapshot.report(snapshot.accounts[usize::from(report.accounts[0])]);
                account_ink(
                    brand,
                    observation
                        .account
                        .curated_key(anchor.harness, &anchor.launch_id),
                    provider.multiple_accounts,
                    icons,
                    palette,
                )
            };
            rows.push(DisplayRow::identified(icon, label, count, role));
            for &reference in &report.reports {
                let (origin, observation) = snapshot.report(reference);
                let launch: String = origin.launch_id.chars().take(8).collect();
                let local_id = omp_observation_id(origin, observation);
                if report.reports.len() == 1 || local_id.is_some() {
                    rows.push(DisplayRow::text(
                        format!("Source {launch}"),
                        local_id.map_or_else(String::new, clean),
                        Role::Muted,
                    ));
                } else {
                    let mut row = DisplayRow::text(format!("Source {launch}"), "", Role::Muted);
                    row.clock = Some(Clock::Observation(observation.observed_at_ms));
                    rows.push(row);
                }
            }

            let mut age = DisplayRow::text(
                if !source.live {
                    "Stale"
                } else if report.reports.len() > 1
                    || matches!(&usage.observation, UsageObservation::Available { windows, .. } if windows.len() > 1)
                {
                    "Oldest sample"
                } else {
                    "Updated"
                },
                "",
                Role::Muted,
            );
            age.clock = Some(Clock::Observation(report.oldest_at_ms));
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
                    .reports
                    .iter()
                    .filter_map(|&reference| account_label(snapshot.report(reference).1))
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
                accounts: report.accounts.clone(),
                live: source.live,
            });
        }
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

fn omp_observation_id<'a>(source: &UsageSource, usage: &'a AccountUsage) -> Option<&'a str> {
    (source.harness == bkpr_protocol::HarnessKind::Omp && usage.account.account_id.is_none())
        .then_some(usage.account.local_id.as_deref())
        .flatten()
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
    use std::{collections::BTreeMap, sync::Arc};

    // These rendering fixtures use independent reports. Daemon tests cover grouping policy.
    impl State {
        fn update_fixture(&mut self, snapshot: UsageSnapshot) {
            let mut view = UsageView {
                instance_id: snapshot.instance_id,
                revision: snapshot.revision,
                sources: snapshot.sources.into_iter().map(Arc::new).collect(),
                ..UsageView::default()
            };
            let mut providers = BTreeMap::<_, UsageProvider>::new();
            for (source_index, source) in view.sources.iter().enumerate() {
                let mut focus = Vec::new();
                for (index, usage) in source.report.accounts.iter().enumerate() {
                    let reference = UsageReportRef(source_index as u16, index as u8);
                    let account = view.accounts.len() as u16;
                    view.accounts.push(reference);
                    if source.report.active.is_empty()
                        || source.report.active.iter().any(|selection| {
                            selection.key(&source.launch_id) == usage.account.key(&source.launch_id)
                        })
                    {
                        focus.push(account);
                    }
                    let (oldest_at_ms, windows) = match &usage.observation {
                        UsageObservation::Available {
                            source_at_ms,
                            windows,
                        } => (
                            windows
                                .iter()
                                .map(|w| {
                                    w.observed_at_ms
                                        .unwrap_or(source_at_ms.unwrap_or(usage.observed_at_ms))
                                })
                                .min()
                                .unwrap_or(usage.observed_at_ms),
                            (0..windows.len())
                                .map(|index| UsageWindowRef(reference, index as u8))
                                .collect(),
                        ),
                        UsageObservation::Unavailable { .. } => (usage.observed_at_ms, Vec::new()),
                    };
                    let kind = if usage.account.account_id.is_some() {
                        UsageGroupKind::Account
                    } else {
                        UsageGroupKind::Unverified
                    };
                    let section = providers
                        .entry(usage.account.provider_id.as_str())
                        .or_insert_with(|| UsageProvider {
                            multiple_accounts: false,
                            summary: Vec::new(),
                            details: Vec::new(),
                        });
                    section.summary.push(UsageSummary {
                        kind,
                        accounts: vec![account],
                        reports: vec![reference],
                        selected: reference,
                        windows,
                        agents: 1,
                    });
                    section.details.push(UsageDetail {
                        accounts: vec![account],
                        reports: vec![reference],
                        agents: 1,
                        oldest_at_ms,
                    });
                    section.multiple_accounts = section.summary.len() > 1;
                }
                view.focus.push(focus);
            }
            view.providers = providers.into_values().collect();
            self.update(view);
        }

        fn take_fixture(&mut self) -> UsageSnapshot {
            let view = self.snapshot.take().unwrap();
            UsageSnapshot {
                instance_id: view.instance_id,
                revision: view.revision,
                sources: view
                    .sources
                    .iter()
                    .map(|source| (**source).clone())
                    .collect(),
            }
        }
    }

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
            state.update_fixture(UsageSnapshot {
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
        state.update_fixture(UsageSnapshot {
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
        let mut snapshot = state.take_fixture();
        let UsageObservation::Available { windows, .. } =
            &mut snapshot.sources[0].report.accounts[0].observation
        else {
            unreachable!()
        };
        windows[0].used = None;
        windows[0].resets_at_ms = None;
        state.update_fixture(snapshot);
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
        let mut snapshot = state.take_fixture();
        snapshot.sources[0].live = false;
        state.update_fixture(snapshot);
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
        let mut snapshot = state.take_fixture();
        snapshot.sources[0].report.accounts[0].account.provider_id = "openai-codex".into();
        snapshot.sources[0].report.active[0].provider_id = "openai-codex".into();
        state.update_fixture(snapshot);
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
        state.update_fixture(UsageSnapshot {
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
            state.update_fixture(UsageSnapshot {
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
        state.update_fixture(UsageSnapshot {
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
        let mut snapshot = state.take_fixture();
        snapshot.sources.push(source("two", Some("b"), &["weekly"]));
        state.update_fixture(snapshot);
        assert_eq!(
            state.rows.iter().filter(|row| row.label == "Work").count(),
            2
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
        state.update_fixture(UsageSnapshot {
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
        let claude = {
            let mut source = source("claude", None, &["five_hour"]);
            source.harness = HarnessKind::Claude;
            let UsageObservation::Available { windows, .. } =
                &mut source.report.accounts[0].observation
            else {
                unreachable!();
            };
            windows[0].duration_seconds = Some(18_000);
            source
        };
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
        state.update_fixture(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![omp, claude],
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
    fn claude_details_show_source_without_exposing_profile_id() {
        let mut profile = source("profile", None, &["five_hour"]);
        profile.harness = HarnessKind::Claude;
        profile.report.accounts[0].account.local_id = Some("claude-profile:opaque".into());
        let mut state = State::default();
        state.update_fixture(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![profile],
        });
        assert!(state.rows.iter().any(|row| row.label == "Source profile"));
        assert!(
            !state
                .rows
                .iter()
                .any(|row| row.value.contains("claude-profile:"))
        );
    }

    #[test]
    fn focus_restyles_daemon_cohorts_without_changing_selected_samples() {
        let mut state = State::default();
        state.update_fixture(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![
                source("a", None, &["5h"]),
                source("b", None, &["5h"]),
                source("c", Some("verified"), &["7d"]),
            ],
        });
        let mut view = state.snapshot.take().unwrap();
        let section = &mut view.providers[0];
        section.summary.remove(1);
        section.summary[0].accounts = vec![0, 1];
        section.summary[0].reports.push(UsageReportRef(1, 0));
        section.summary[0].selected = UsageReportRef(1, 0);
        section.summary[0].windows = vec![UsageWindowRef(UsageReportRef(1, 0), 0)];
        section.summary[0].agents = 2;
        state.update(view);
        let summary = |state: &State| {
            state
                .summary
                .iter()
                .filter(|row| row.compact.is_some())
                .map(|row| (row.value.clone(), row.deemphasized))
                .collect::<Vec<_>>()
        };
        for launch in ["a", "b"] {
            state.focus(Some(launch));
            assert_eq!(
                summary(&state),
                [("75%".into(), false), ("75%".into(), true)]
            );
        }
        state.focus(Some("c"));
        assert_eq!(
            summary(&state),
            [("75%".into(), true), ("75%".into(), false)]
        );
    }

    /// Merges the first provider's leading fixture groups into one curated Summary group.
    fn fold_summary(view: &mut UsageView, groups: usize, one_account: bool, agents: u16) {
        let section = &mut view.providers[0];
        let merged: Vec<_> = section.summary.drain(..groups).collect();
        let mut group = merged[0].clone();
        group.agents = agents;
        group.reports = merged.iter().flat_map(|g| g.reports.clone()).collect();
        if !one_account {
            group.accounts = merged.iter().flat_map(|g| g.accounts.clone()).collect();
        }
        section.multiple_accounts = !one_account || !section.summary.is_empty();
        section.summary.insert(0, group);
    }

    fn summary_text(state: &State) -> Vec<(&str, &str, Option<bool>)> {
        state
            .summary
            .iter()
            .filter(|row| row.compact.is_none())
            .map(|row| {
                (
                    row.label.as_str(),
                    row.value.as_str(),
                    row.badge.map(|badge| badge.deemphasized),
                )
            })
            .collect()
    }

    fn curated(sources: Vec<UsageSource>, curate: impl FnOnce(&mut UsageView)) -> State {
        let mut state = State::default();
        state.update_fixture(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources,
        });
        let mut view = state.snapshot.take().unwrap();
        curate(&mut view);
        state.update(view);
        state
    }

    #[test]
    fn one_shared_account_shows_its_agents_on_the_provider_heading() {
        let sources = ["a", "b", "c"]
            .map(|launch| {
                let mut source = source(launch, Some("seat"), &["7d"]);
                let account = &mut source.report.accounts[0].account;
                account.provider_id = "openai-codex".into();
                account.provider_name = "OpenAI Codex".into();
                source.report.active[0].provider_id = "openai-codex".into();
                source
            })
            .to_vec();
        let mut state = curated(sources, |view| {
            fold_summary(view, 3, true, 3);
            view.focus = vec![vec![0], vec![0], vec![]];
        });
        assert_eq!(
            summary_text(&state),
            [("OpenAI Codex", "3", Some(false))],
            "a lone provider still needs a row for its count"
        );
        state.focus(Some("c"));
        assert_eq!(summary_text(&state), [("OpenAI Codex", "3", Some(true))]);
        assert!(state.summary.iter().all(|row| row.deemphasized));
        state.focus(Some("a"));
        assert_eq!(summary_text(&state), [("OpenAI Codex", "3", Some(false))]);
    }

    #[test]
    fn folded_accounts_keep_their_count_on_a_sole_provider_heading() {
        let state = curated(
            vec![source("a", None, &["5h"]), source("b", None, &["5h"])],
            |view| fold_summary(view, 2, false, 2),
        );
        assert_eq!(summary_text(&state), [("Anthropic", "2", Some(false))]);
    }

    #[test]
    fn several_account_groups_own_their_counts_below_a_plain_heading() {
        let labeled = |launch, account: &str| {
            let mut source = source(launch, Some(account), &["5h"]);
            source.report.accounts[0].account.account_label = Some(account.into());
            source
        };
        let mut state = curated(
            vec![
                source("a", None, &["5h"]),
                source("b", None, &["5h"]),
                labeled("c", "Personal"),
                labeled("d", "Work"),
            ],
            |view| {
                fold_summary(view, 2, false, 2);
                view.providers[0].summary[1].agents = 4;
            },
        );
        assert_eq!(
            summary_text(&state),
            [
                ("Anthropic", "", None),
                ("Unverified", "2", Some(false)),
                ("Personal", "4", Some(false)),
                ("Work", "", None),
            ]
        );
        state.focus(Some("c"));
        assert_eq!(
            summary_text(&state),
            [
                ("Anthropic", "", None),
                ("Unverified", "2", Some(true)),
                ("Personal", "4", Some(false)),
                ("Work", "", None),
            ]
        );
        assert!(!state.summary[0].deemphasized);
    }

    #[test]
    fn single_agent_summary_adds_no_heading_or_badge() {
        let state = curated(vec![source("a", Some("seat"), &["5h"])], |_| {});
        assert!(summary_text(&state).is_empty());
        assert!(state.summary.iter().all(|row| row.badge.is_none()));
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
        state.update_fixture(UsageSnapshot {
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
        let mut snapshot = state.take_fixture();
        snapshot.sources[0].report.active[0].local_id = None;
        state.update_fixture(snapshot);
        assert!(
            state
                .summary
                .iter()
                .filter(|row| row.fraction.is_some())
                .all(|row| row.gauge_role == Role::Warning && row.deemphasized)
        );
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
        state.update_fixture(snapshot.clone());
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
        custom.update_fixture(snapshot);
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
        state.update_fixture(UsageSnapshot {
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
        state.update_fixture(UsageSnapshot {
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
    fn pane_scope_follows_reported_credentials_without_guessing_an_ambiguous_account() {
        let first = source("one", Some("a"), &["Anthropic A"]);
        let second = source("two", Some("b"), &["Anthropic B"]);
        let mut openai = source("openai", Some("c"), &["OpenAI bucket"]);
        openai.report.accounts[0].account.provider_id = "openai".into();
        openai.report.accounts[0].account.provider_name = "OpenAI".into();
        openai.report.active[0].provider_id = "openai".into();
        let mut state = State::default();
        state.update_fixture(UsageSnapshot {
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
        let mut snapshot = state.take_fixture();
        snapshot.sources[0].report.active[0].account_id = None;
        state.update_fixture(snapshot);
        assert_eq!(
            roles(&state),
            [
                (Role::Warning, true),
                (Role::Warning, true),
                (Role::Warning, true)
            ]
        );
        let mut snapshot = state.take_fixture();
        snapshot.sources[0].report.active.clear();
        snapshot.sources[1].live = false;
        state.update_fixture(snapshot);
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
        state.update_fixture(UsageSnapshot {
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
            chat_panes: Vec::new(),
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

        let mut snapshot = state.take_fixture();
        snapshot
            .sources
            .push(source("shell", Some("shell-account"), &["shell"]));
        state.update_fixture(snapshot);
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
        state.update_fixture(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "live");
        assert!(state.next_version_warning().is_none());
        state.update_fixture(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        state.unavailable("Observer disconnected; upgrade text is not a typed requirement");
        assert!(state.next_version_warning().is_none());
        state.update_fixture(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        snapshot.sources[0].live = true;
        state.update_fixture(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "retired");
        assert!(state.next_version_warning().is_none());
        for source in &mut snapshot.sources {
            source.live = false;
        }
        state.update_fixture(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        for source in &mut snapshot.sources {
            source.live = true;
        }
        state.update_fixture(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        snapshot.instance_id = "replacement".into();
        state.update_fixture(snapshot.clone());
        assert_eq!(state.next_version_warning().unwrap().launch_id, "retired");
        assert_eq!(state.next_version_warning().unwrap().launch_id, "live");
        assert!(state.next_version_warning().is_none());
        snapshot.sources.clear();
        state.update_fixture(snapshot.clone());
        assert!(state.next_version_warning().is_none());
        let mut replacement = source("new-launch", Some("a"), &[]);
        replacement.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: Some("0.1.0".into()),
            minimum_version: "9.0.0".into(),
        });
        snapshot.sources.push(replacement);
        state.update_fixture(snapshot);
        assert_eq!(
            state.next_version_warning().unwrap().launch_id,
            "new-launch"
        );
        assert!(state.next_version_warning().is_none());
    }
}
