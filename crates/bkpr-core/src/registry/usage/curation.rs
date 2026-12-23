mod grouping;
#[cfg(test)]
mod tests;

use bkpr_protocol::{HarnessKind, usage::*};
use grouping::{DeadlinePrecision, ReportKey};
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    sync::Arc,
};

struct Inputs<'a> {
    sources: &'a [Arc<UsageSource>],
}

impl Inputs<'_> {
    fn report(
        &self,
        UsageReportRef(source, account): UsageReportRef,
    ) -> (&UsageSource, &AccountUsage) {
        let source = &self.sources[usize::from(source)];
        (source, &source.report.accounts[usize::from(account)])
    }

    fn report_rank(&self, reference: UsageReportRef) -> (bool, bool, u64, &str, u8) {
        let (source, usage) = self.report(reference);
        let windows = windows(usage);
        let stamp = windows
            .iter()
            .filter(|window| has_quantity(window))
            .map(|w| rank_stamp(source, usage.window_sample_at_ms(w)))
            .max();
        (
            stamp.is_some(),
            !windows.is_empty(),
            stamp.unwrap_or_else(|| rank_stamp(source, report_stamp(usage))),
            &source.launch_id,
            reference.1,
        )
    }

    fn select_windows(&self, reports: &[UsageReportRef]) -> Vec<UsageWindowRef> {
        let mut selected = BTreeMap::new();
        for &reference in reports {
            let (source, usage) = self.report(reference);
            for (index, window) in windows(usage).iter().enumerate() {
                let rank = (
                    has_quantity(window),
                    rank_stamp(source, usage.window_sample_at_ms(window)),
                    &source.launch_id,
                    reference.1,
                );
                let entry = selected
                    .entry(window.id.as_str())
                    .or_insert((rank, UsageWindowRef(reference, index as u8)));
                if rank > entry.0 {
                    *entry = (rank, UsageWindowRef(reference, index as u8));
                }
            }
        }
        selected
            .into_values()
            .map(|(_, reference)| reference)
            .collect()
    }

    fn oldest(&self, reference: UsageReportRef) -> u64 {
        let (_, usage) = self.report(reference);
        windows(usage)
            .iter()
            .map(|window| usage.window_sample_at_ms(window))
            .min()
            .unwrap_or_else(|| report_stamp(usage))
    }
}

fn rank_stamp(source: &UsageSource, stamp: u64) -> u64 {
    // A native clock ahead of the immutable daemon receipt cannot outrank a known sample.
    if stamp <= source.observed_at_ms {
        stamp
    } else {
        0
    }
}

fn report_stamp(usage: &AccountUsage) -> u64 {
    match &usage.observation {
        UsageObservation::Available { source_at_ms, .. } => {
            source_at_ms.unwrap_or(usage.observed_at_ms)
        }
        UsageObservation::Unavailable { .. } => usage.observed_at_ms,
    }
}

fn has_quantity(window: &UsageWindow) -> bool {
    window.used.is_some() || window.remaining.is_some() || window.limit.is_some()
}

fn windows(usage: &AccountUsage) -> &[UsageWindow] {
    match &usage.observation {
        UsageObservation::Available { windows, .. } => windows,
        UsageObservation::Unavailable { .. } => &[],
    }
}

fn profile<'a>(source: &UsageSource, usage: &'a AccountUsage) -> Option<&'a str> {
    usage.account.claude_profile_id(source.harness)
}

fn separate_unverified(source: &UsageSource, usage: &AccountUsage) -> bool {
    usage.account.account_id.is_none()
        && (source.harness == HarnessKind::Omp
            || source.opencode_workspace_id(&usage.account).is_some()
            || source.harness == HarnessKind::Opencode && usage.account.local_id.is_none())
}

/// Explicit product fallback: Omp's unattributed OpenCode Go reports lack a
/// cross-launch credential identity, so all such reports are assumed to belong
/// to one account. Separate keys in one Omp profile will merge.
fn assumed_single_omp_opencode_go(
    source: &UsageSource,
    provider_id: &str,
    account_id: Option<&str>,
) -> bool {
    source.harness == HarnessKind::Omp && provider_id == "opencode-go" && account_id.is_none()
}

fn account_group_key<'a>(source: &'a UsageSource, usage: &'a AccountUsage) -> UsageAccountKey<'a> {
    usage.account.curated_key(source.harness, &source.launch_id)
}

fn selection_group_key<'a>(
    source: &'a UsageSource,
    selection: &'a UsageSelection,
) -> Option<UsageAccountKey<'a>> {
    if assumed_single_omp_opencode_go(
        source,
        &selection.provider_id,
        selection.account_id.as_deref(),
    ) && let Some(local_id) = selection.local_id.as_deref()
    {
        return source
            .report
            .accounts
            .iter()
            .find(|usage| {
                usage.account.provider_id == selection.provider_id
                    && usage.account.account_id.is_none()
                    && usage.account.local_id.as_deref() == Some(local_id)
            })
            .map(|usage| account_group_key(source, usage));
    }
    Some(selection.key(&source.launch_id))
}

fn unavailable(usage: &AccountUsage) -> Option<&str> {
    match &usage.observation {
        UsageObservation::Available { windows, .. } => {
            windows.is_empty().then_some("No reported windows")
        }
        UsageObservation::Unavailable { reason } => Some(reason),
    }
}

#[derive(PartialEq, Eq, Hash)]
enum SummaryMatch<'a> {
    Profile(&'a str),
    Equivalent(ReportKey<'a>),
}

#[derive(PartialEq, Eq, Hash)]
enum DetailMatch<'a> {
    Allowances(Option<&'a str>, Option<&'a str>, ReportKey<'a>),
    Unavailable(&'a str),
}

fn agents(reports: &[UsageReportRef]) -> u16 {
    reports.chunk_by(|left, right| left.0 == right.0).count() as u16
}

fn summary(inputs: &Inputs<'_>, offset: u16, groups: &[Vec<UsageReportRef>]) -> Vec<UsageSummary> {
    let mut summary: Vec<UsageSummary> = Vec::new();
    let mut summary_classes = HashMap::new();
    for (index, reports) in groups.iter().enumerate() {
        let account = offset + index as u16;
        let first = reports[0];
        let (source, usage) = inputs.report(first);
        let group_kind = UsageGroupKind::from_account(source.harness, &usage.account);
        let class = if let Some(key) = profile(source, usage) {
            Some(SummaryMatch::Profile(key))
        } else if group_kind == UsageGroupKind::Unverified
            && !windows(usage).is_empty()
            && !separate_unverified(source, usage)
        {
            Some(SummaryMatch::Equivalent(ReportKey::new(
                usage,
                DeadlinePrecision::Second,
            )))
        } else {
            None
        };
        let section = class.map_or(summary.len(), |class| {
            *summary_classes.entry(class).or_insert(summary.len())
        });
        if let Some(existing) = summary.get_mut(section) {
            existing.accounts.push(account);
            existing.reports.extend_from_slice(reports);
        } else {
            summary.push(UsageSummary {
                kind: group_kind,
                accounts: vec![account],
                reports: reports.clone(),
                selected: first,
                windows: Vec::new(),
                agents: 0,
            });
        }
    }

    for group in &mut summary {
        let profile = group.kind == UsageGroupKind::LocalProfile;
        group.selected = *group
            .reports
            .iter()
            .max_by_key(|&&reference| inputs.report_rank(reference))
            .unwrap();
        // A Claude profile can change logins. Keep the winning measured report whole.
        let samples = if profile {
            std::slice::from_ref(&group.selected)
        } else {
            &group.reports
        };
        group.windows = inputs.select_windows(samples);
        group.reports.sort_unstable();
        group.agents = agents(&group.reports);
    }
    summary
}

fn details(inputs: &Inputs<'_>, offset: u16, groups: &[Vec<UsageReportRef>]) -> Vec<UsageDetail> {
    let mut details: Vec<UsageDetail> = Vec::new();
    let mut detail_classes = HashMap::new();
    for (index, reports) in groups.iter().enumerate() {
        let account = offset + index as u16;
        for &reference in reports {
            let (source, usage) = inputs.report(reference);
            let section = if !windows(usage).is_empty() && separate_unverified(source, usage) {
                details.len()
            } else {
                let class = if let Some(reason) = unavailable(usage) {
                    DetailMatch::Unavailable(reason)
                } else {
                    DetailMatch::Allowances(
                        usage.account.account_id.as_deref(),
                        profile(source, usage),
                        ReportKey::new(usage, DeadlinePrecision::Exact),
                    )
                };
                *detail_classes.entry(class).or_insert(details.len())
            };
            let oldest = inputs.oldest(reference);
            if let Some(detail) = details.get_mut(section) {
                if detail.accounts.last() != Some(&account) {
                    detail.accounts.push(account);
                }
                detail.reports.push(reference);
                detail.oldest_at_ms = detail.oldest_at_ms.min(oldest);
            } else {
                details.push(UsageDetail {
                    accounts: vec![account],
                    reports: vec![reference],
                    agents: 0,
                    oldest_at_ms: oldest,
                });
            }
        }
    }
    for detail in &mut details {
        detail.reports.sort_unstable();
        detail.agents = agents(&detail.reports);
    }
    details
}

/// Compact groups of one revision, shared by every client's Summary and by usage events.
#[derive(Debug)]
pub(super) struct Summaries {
    /// Reports of each account in canonical order.
    groups: Vec<Vec<UsageReportRef>>,
    /// Range of accounts and Summary groups of each provider.
    providers: Vec<(Range<usize>, Vec<UsageSummary>)>,
}

/// Group one revision the way Summary displays it, without building Details.
pub(super) fn summarize(sources: &[Arc<UsageSource>]) -> Summaries {
    let inputs = Inputs { sources };
    let mut orders = BTreeMap::<UsageAccountKey<'_>, Vec<UsageReportRef>>::new();
    for (index, source) in sources.iter().enumerate() {
        for (account, usage) in source.report.accounts.iter().enumerate() {
            orders
                .entry(account_group_key(source, usage))
                .or_default()
                .push(UsageReportRef(index as u16, account as u8));
        }
    }
    let ids: Vec<_> = orders.keys().map(|key| key.provider_id).collect();
    let groups: Vec<_> = orders.into_values().collect();
    let mut start = 0;
    let providers = ids
        .chunk_by(|left, right| left == right)
        .map(|accounts| {
            let range = start..start + accounts.len();
            start = range.end;
            let summary = summary(&inputs, range.start as u16, &groups[range.clone()]);
            (range, summary)
        })
        .collect();
    Summaries { groups, providers }
}

/// One displayed Summary group without a verified account.
pub(super) struct UnverifiedRow<'a> {
    pub(super) reports: Vec<(&'a UsageSource, &'a AccountUsage)>,
    /// Exact samples that the group displays.
    pub(super) windows: Vec<(&'a UsageSource, &'a AccountUsage, &'a UsageWindow)>,
}

impl Summaries {
    pub(super) fn unverified<'a>(
        &'a self,
        sources: &'a [Arc<UsageSource>],
    ) -> impl Iterator<Item = UnverifiedRow<'a>> {
        self.providers
            .iter()
            .flat_map(|(_, summary)| summary)
            .filter(|group| group.kind != UsageGroupKind::Account)
            .map(move |group| {
                let report = |&reference: &UsageReportRef| {
                    let UsageReportRef(source, account) = reference;
                    let source: &UsageSource = &sources[usize::from(source)];
                    (source, &source.report.accounts[usize::from(account)])
                };
                UnverifiedRow {
                    reports: group.reports.iter().map(report).collect(),
                    windows: group
                        .windows
                        .iter()
                        .map(|UsageWindowRef(reference, index)| {
                            let (source, usage) = report(reference);
                            (source, usage, &windows(usage)[usize::from(*index)])
                        })
                        .collect(),
                }
            })
    }
}

/// Produce one immutable view from the sources captured in the same store revision.
pub(super) fn project(
    instance_id: String,
    revision: u64,
    sources: Arc<[Arc<UsageSource>]>,
    summaries: &Summaries,
) -> UsageView {
    let inputs = Inputs { sources: &sources };
    let Summaries { groups, providers } = summaries;
    let anchors: Vec<_> = groups.iter().map(|reports| reports[0]).collect();
    let mut provider_counts = HashMap::<&str, usize>::new();
    let mut positions = HashMap::with_capacity(anchors.len());
    for (index, &anchor) in anchors.iter().enumerate() {
        let (source, usage) = inputs.report(anchor);
        let key = account_group_key(source, usage);
        *provider_counts.entry(key.provider_id).or_default() += 1;
        positions.insert(key, index as u16);
    }
    let providers = providers
        .iter()
        .map(|(range, summary)| UsageProvider {
            multiple_accounts: range.len() > 1,
            summary: summary.clone(),
            details: details(&inputs, range.start as u16, &groups[range.clone()]),
        })
        .collect();

    let focus = sources
        .iter()
        .map(|source| {
            let mut selected = Vec::new();
            if source.report.active.is_empty() {
                selected.extend(
                    source
                        .report
                        .accounts
                        .iter()
                        .map(|usage| positions[&account_group_key(source, usage)]),
                );
            } else {
                for selection in &source.report.active {
                    if selection.account_id.is_some() || selection.local_id.is_some() {
                        if let Some(key) = selection_group_key(source, selection)
                            && let Some(&account) = positions.get(&key)
                        {
                            selected.push(account);
                        }
                    } else {
                        let mut reported = source
                            .report
                            .accounts
                            .iter()
                            .filter(|usage| usage.account.provider_id == selection.provider_id);
                        if let Some(usage) = reported.next()
                            && (usage.account.account_id.is_none()
                                || provider_counts[selection.provider_id.as_str()] == 1)
                        {
                            let account = positions[&account_group_key(source, usage)];
                            if reported.all(|other| {
                                positions[&account_group_key(source, other)] == account
                            }) {
                                selected.push(account);
                            }
                        }
                    }
                }
            }
            selected.sort_unstable();
            selected.dedup();
            selected
        })
        .collect();

    UsageView {
        instance_id,
        revision,
        sources,
        accounts: anchors,
        focus,
        providers,
    }
}
