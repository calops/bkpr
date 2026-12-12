use super::types::{read_text, write_text};
use super::{Budget, g};
use crate::usage::*;
use anyhow::{Result, bail, ensure};
use planus::{Builder, Offset};

pub(super) fn write_report(
    b: &mut Builder,
    r: &UsageReport,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::UsageReport>> {
    budget.node(depth)?;
    r.validate()?;
    budget.vector(r.accounts.len(), std::mem::size_of::<AccountUsage>())?;
    budget.vector(r.active.len(), std::mem::size_of::<UsageSelection>())?;
    let mut accounts = Vec::with_capacity(r.accounts.len());
    for a in &r.accounts {
        budget.node(depth + 1)?;
        let provider = write_text(b, &a.account.provider_id, budget)?;
        let name = write_text(b, &a.account.provider_name, budget)?;
        let id = a
            .account
            .account_id
            .as_deref()
            .map(|s| write_text(b, s, budget))
            .transpose()?;
        let local_id = a
            .account
            .local_id
            .as_deref()
            .map(|s| write_text(b, s, budget))
            .transpose()?;
        let label = a
            .account
            .account_label
            .as_deref()
            .map(|s| write_text(b, s, budget))
            .transpose()?;
        let (source_at, windows, reason) = match &a.observation {
            UsageObservation::Available {
                source_at_ms,
                windows,
            } => (*source_at_ms, windows.as_slice(), None),
            UsageObservation::Unavailable { reason } => (None, &[][..], Some(reason.as_str())),
        };
        let reason = reason.map(|s| write_text(b, s, budget)).transpose()?;
        budget.vector(windows.len(), std::mem::size_of::<UsageWindow>())?;
        let mut offsets = Vec::with_capacity(windows.len());
        for w in windows {
            budget.node(depth + 2)?;
            let id = write_text(b, &w.id, budget)?;
            let label = write_text(b, &w.label, budget)?;
            let (unit, detail) = match &w.unit {
                UsageUnit::Fraction {} => (0, None),
                UsageUnit::Tokens {} => (1, None),
                UsageUnit::Requests {} => (2, None),
                UsageUnit::Credits {} => (3, None),
                UsageUnit::Currency { code } => (4, Some(code.as_str())),
                UsageUnit::Other { label } => (5, Some(label.as_str())),
                UsageUnit::Resets {} => (6, None),
            };
            let detail = detail.map(|s| write_text(b, s, budget)).transpose()?;
            budget.vector(w.notes.len(), std::mem::size_of::<planus::Offset<str>>())?;
            let notes = w
                .notes
                .iter()
                .map(|note| write_text(b, note, budget))
                .collect::<Result<Vec<_>>>()?;
            let notes = b.create_vector(&notes);
            offsets.push(g::UsageWindow::create(
                b,
                id,
                label,
                unit,
                detail,
                w.used,
                w.remaining,
                w.limit,
                w.resets_at_ms,
                w.duration_seconds,
                notes,
                w.limited,
                w.next_expiry_at_ms,
                w.observed_at_ms,
            ));
        }
        let windows = b.create_vector(&offsets);
        accounts.push(g::AccountUsage::create(
            b,
            provider,
            name,
            id,
            label,
            a.observed_at_ms,
            reason,
            source_at,
            windows,
            local_id,
        ));
    }
    let mut active = Vec::with_capacity(r.active.len());
    for a in &r.active {
        budget.node(depth + 1)?;
        let provider = write_text(b, &a.provider_id, budget)?;
        let id = a
            .account_id
            .as_deref()
            .map(|s| write_text(b, s, budget))
            .transpose()?;
        let local_id = a
            .local_id
            .as_deref()
            .map(|s| write_text(b, s, budget))
            .transpose()?;
        active.push(g::UsageSelection::create(b, provider, id, local_id));
    }
    let accounts = b.create_vector(&accounts);
    let active = b.create_vector(&active);
    let version_requirement = r
        .version_requirement
        .as_ref()
        .map(|r| -> Result<_> {
            budget.node(depth + 1)?;
            let actual = r
                .actual_version
                .as_deref()
                .map(|s| write_text(b, s, budget))
                .transpose()?;
            let minimum = write_text(b, &r.minimum_version, budget)?;
            Ok(g::UsageVersionRequirement::create(b, actual, minimum))
        })
        .transpose()?;
    Ok(g::UsageReport::create(
        b,
        r.sequence,
        accounts,
        active,
        version_requirement,
    ))
}

pub(super) fn read_report(
    r: g::UsageReportRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<UsageReport> {
    budget.node(depth)?;
    let accounts = r.accounts()?;
    let active = r.active()?;
    ensure!(
        accounts.len() <= MAX_ACCOUNTS && active.len() <= MAX_ACCOUNTS,
        "too many usage accounts"
    );
    budget.vector(accounts.len(), std::mem::size_of::<AccountUsage>())?;
    budget.vector(active.len(), std::mem::size_of::<UsageSelection>())?;
    let mut out = UsageReport {
        sequence: r.sequence()?,
        accounts: Vec::with_capacity(accounts.len()),
        active: Vec::with_capacity(active.len()),
        version_requirement: r
            .version_requirement()?
            .map(|r| -> Result<_> {
                budget.node(depth + 1)?;
                Ok(UsageVersionRequirement {
                    actual_version: r
                        .actual_version()?
                        .map(|s| read_text(s, budget))
                        .transpose()?,
                    minimum_version: read_text(r.minimum_version()?, budget)?,
                })
            })
            .transpose()?,
    };
    for a in accounts {
        budget.node(depth + 1)?;
        let a = a?;
        let account = UsageAccount {
            provider_id: read_text(a.provider_id()?, budget)?,
            provider_name: read_text(a.provider_name()?, budget)?,
            account_id: a.account_id()?.map(|s| read_text(s, budget)).transpose()?,
            account_label: a
                .account_label()?
                .map(|s| read_text(s, budget))
                .transpose()?,
            local_id: a.local_id()?.map(|s| read_text(s, budget)).transpose()?,
        };
        let windows = a.windows()?;
        ensure!(windows.len() <= MAX_WINDOWS, "too many usage windows");
        budget.vector(windows.len(), std::mem::size_of::<UsageWindow>())?;
        let mut decoded = Vec::with_capacity(windows.len());
        for w in windows {
            budget.node(depth + 2)?;
            let w = w?;
            let detail = w.unit_label()?.map(|s| read_text(s, budget)).transpose()?;
            let unit = match (w.unit()?, detail) {
                (0, None) => UsageUnit::Fraction {},
                (1, None) => UsageUnit::Tokens {},
                (2, None) => UsageUnit::Requests {},
                (3, None) => UsageUnit::Credits {},
                (4, Some(code)) => UsageUnit::Currency { code },
                (5, Some(label)) => UsageUnit::Other { label },
                (6, None) => UsageUnit::Resets {},
                _ => bail!("invalid native usage unit"),
            };
            let mut notes = Vec::new();
            if let Some(native_notes) = w.notes()? {
                ensure!(
                    native_notes.len() <= MAX_WINDOW_NOTES,
                    "too many usage window qualifiers"
                );
                budget.vector(native_notes.len(), std::mem::size_of::<String>())?;
                notes.reserve_exact(native_notes.len());
                for note in native_notes {
                    notes.push(read_text(note?, budget)?);
                }
            }
            decoded.push(UsageWindow {
                id: read_text(w.id()?, budget)?,
                label: read_text(w.label()?, budget)?,
                unit,
                used: w.used()?,
                remaining: w.remaining()?,
                limit: w.limit()?,
                resets_at_ms: w.resets_at_ms()?,
                duration_seconds: w.duration_seconds()?,
                notes,
                limited: w.limited()?,
                next_expiry_at_ms: w.next_expiry_at_ms()?,
                observed_at_ms: w.observed_at_ms()?,
            });
        }
        let observation = match a.unavailable_reason()? {
            Some(reason) => {
                ensure!(
                    decoded.is_empty() && a.source_at_ms()?.is_none(),
                    "unavailable usage contains data"
                );
                UsageObservation::Unavailable {
                    reason: read_text(reason, budget)?,
                }
            }
            None => UsageObservation::Available {
                source_at_ms: a.source_at_ms()?,
                windows: decoded,
            },
        };
        out.accounts.push(AccountUsage {
            account,
            observed_at_ms: a.observed_at_ms()?,
            observation,
        });
    }
    for a in active {
        budget.node(depth + 1)?;
        let a = a?;
        out.active.push(UsageSelection {
            provider_id: read_text(a.provider_id()?, budget)?,
            account_id: a.account_id()?.map(|s| read_text(s, budget)).transpose()?,
            local_id: a.local_id()?.map(|s| read_text(s, budget)).transpose()?,
        });
    }
    out.validate()?;
    Ok(out)
}
