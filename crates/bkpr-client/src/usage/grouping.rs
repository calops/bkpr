use bkpr_protocol::usage::{AccountUsage, UsageObservation, UsageUnit, UsageWindow};
use std::hash::{Hash, Hasher};

/// Refill deadline resolution used when grouping reports.
#[derive(Clone, Copy)]
pub(super) enum DeadlinePrecision {
    /// Keep the native millisecond deadline in Details.
    Exact,
    /// Coalesce refill deadlines in the same whole second in Summary only.
    Second,
}

/// Native usage facts within a provider, independent of sample age and window order.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct ReportKey<'a> {
    label: Option<&'a str>,
    observation: ObservationKey<'a>,
}

impl<'a> ReportKey<'a> {
    /// Borrow the native facts used to compare provider-local reports.
    pub(super) fn new(usage: &'a AccountUsage, precision: DeadlinePrecision) -> Self {
        let observation = match &usage.observation {
            UsageObservation::Available { windows, .. } => {
                ObservationKey::Available(AvailableKey {
                    windows: Windows::new(windows),
                    precision,
                })
            }
            UsageObservation::Unavailable { reason } => ObservationKey::Unavailable(reason),
        };
        Self {
            label: usage.account.account_label.as_deref(),
            observation,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum ObservationKey<'a> {
    Available(AvailableKey<'a>),
    Unavailable(&'a str),
}

struct AvailableKey<'a> {
    windows: Windows<'a>,
    precision: DeadlinePrecision,
}

impl AvailableKey<'_> {
    fn keys(&self) -> impl Iterator<Item = WindowKey<'_>> {
        self.windows
            .iter()
            .map(|window| WindowKey::new(window, self.precision))
    }
}

impl PartialEq for AvailableKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.windows.len() == other.windows.len() && self.keys().eq(other.keys())
    }
}

impl Eq for AvailableKey<'_> {}

impl Hash for AvailableKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.windows.len().hash(state);
        for key in self.keys() {
            key.hash(state);
        }
    }
}

// IDs are unique in validated reports. The usual sorted case needs no allocation.
enum Windows<'a> {
    Sorted(&'a [UsageWindow]),
    Reordered(Vec<&'a UsageWindow>),
}

impl<'a> Windows<'a> {
    fn new(windows: &'a [UsageWindow]) -> Self {
        if windows.is_sorted_by(|left, right| left.id < right.id) {
            return Self::Sorted(windows);
        }
        let mut ordered: Vec<_> = windows.iter().collect();
        ordered.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Self::Reordered(ordered)
    }

    fn len(&self) -> usize {
        match self {
            Self::Sorted(windows) => windows.len(),
            Self::Reordered(windows) => windows.len(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = &'a UsageWindow> + '_ {
        let (sorted, reordered): (&[_], &[_]) = match self {
            Self::Sorted(windows) => (windows, &[]),
            Self::Reordered(windows) => (&[], windows),
        };
        sorted.iter().chain(reordered.iter().copied())
    }
}

#[derive(PartialEq, Eq, Hash)]
struct WindowKey<'a> {
    id: &'a str,
    label: &'a str,
    unit: UnitKey<'a>,
    amounts: [Option<u64>; 3],
    refill_ms: Option<u64>,
    duration_seconds: Option<u64>,
    notes: &'a [String],
    limited: Option<bool>,
    next_expiry_at_ms: Option<u64>,
}

impl<'a> WindowKey<'a> {
    fn new(window: &'a UsageWindow, precision: DeadlinePrecision) -> Self {
        let UsageWindow {
            id,
            label,
            unit,
            used,
            remaining,
            limit,
            resets_at_ms,
            duration_seconds,
            notes,
            limited,
            next_expiry_at_ms,
            observed_at_ms: _,
        } = window;
        Self {
            id,
            label,
            unit: UnitKey(unit),
            // Validated quantities are finite; signed zero is the only bitwise alias.
            amounts: [*used, *remaining, *limit]
                .map(|amount| amount.map(|value| if value == 0.0 { 0 } else { value.to_bits() })),
            refill_ms: match precision {
                DeadlinePrecision::Exact => *resets_at_ms,
                DeadlinePrecision::Second => resets_at_ms.map(|ms| ms / 1_000 * 1_000),
            },
            duration_seconds: *duration_seconds,
            notes,
            limited: *limited,
            next_expiry_at_ms: *next_expiry_at_ms,
        }
    }
}

#[derive(PartialEq, Eq)]
struct UnitKey<'a>(&'a UsageUnit);

impl Hash for UnitKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self.0).hash(state);
        match self.0 {
            UsageUnit::Currency { code } => code.hash(state),
            UsageUnit::Other { label } => label.hash(state),
            UsageUnit::Fraction {}
            | UsageUnit::Tokens {}
            | UsageUnit::Requests {}
            | UsageUnit::Credits {}
            | UsageUnit::Resets {} => {}
        }
    }
}
