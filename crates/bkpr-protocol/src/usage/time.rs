//! Relative native quota times and the next instant their displayed units change.
use std::fmt;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Unknown,
    Due,
    Duration(u64),
}

/// Human-readable duration with an exact one-shot refresh deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelativeTime {
    kind: Kind,
    /// Next Unix-millisecond instant that can change the label; absent for stable states.
    pub next_change_at_ms: Option<u64>,
}

impl RelativeTime {
    /// Whether a usable native timestamp is unavailable or ahead of the observer clock.
    pub fn is_unknown(&self) -> bool {
        matches!(self.kind, Kind::Unknown)
    }

    /// Whether the reported reset deadline has elapsed without new allowance data.
    pub fn is_due(&self) -> bool {
        matches!(self.kind, Kind::Due)
    }

    /// Show native reset remaining without inferring allowance renewal after its deadline.
    pub fn until_reset(resets_at_ms: Option<u64>, now_ms: u64) -> Self {
        let Some(reset) = resets_at_ms else {
            return Self {
                kind: Kind::Unknown,
                next_change_at_ms: None,
            };
        };
        if reset <= now_ms {
            return Self {
                kind: Kind::Due,
                next_change_at_ms: None,
            };
        }
        let remaining = reset - now_ms;
        let quantum = if remaining >= DAY { HOUR } else { MINUTE };
        let next = if remaining < MINUTE {
            reset
        } else {
            now_ms.saturating_add(remaining % quantum).saturating_add(1)
        };
        Self {
            kind: Kind::Duration(remaining),
            next_change_at_ms: Some(next),
        }
    }

    /// Show observation age; zero or a future collector clock is unknown, not fresh.
    pub fn observation_age(observed_at_ms: u64, now_ms: u64) -> Self {
        if observed_at_ms == 0 || observed_at_ms > now_ms {
            return Self {
                kind: Kind::Unknown,
                next_change_at_ms: (observed_at_ms > now_ms).then_some(observed_at_ms),
            };
        }
        let age = now_ms - observed_at_ms;
        let quantum = if age >= DAY { HOUR } else { MINUTE };
        Self {
            kind: Kind::Duration(age),
            next_change_at_ms: now_ms.checked_add(quantum - age % quantum),
        }
    }
}

impl fmt::Display for RelativeTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Unknown => f.write_str("unknown"),
            Kind::Due => f.write_str("due"),
            Kind::Duration(ms) if ms >= DAY => write!(f, "{}d {}h", ms / DAY, ms % DAY / HOUR),
            Kind::Duration(ms) if ms >= HOUR => write!(f, "{}h {}m", ms / HOUR, ms % HOUR / MINUTE),
            Kind::Duration(ms) if ms >= MINUTE => write!(f, "{}m", ms / MINUTE),
            Kind::Duration(_) => f.write_str("<1m"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_deadlines_follow_visible_units_without_fabricating_refill() {
        let now = DAY * 10;
        for (remaining, expected) in [
            (2 * DAY + 3 * HOUR + 10_000, "2d 3h"),
            (3 * HOUR + 20 * MINUTE + 1000, "3h 20m"),
            (15 * MINUTE + 9000, "15m"),
            (50_000, "<1m"),
        ] {
            let reset = now + remaining;
            let value = RelativeTime::until_reset(Some(reset), now);
            assert_eq!(value.to_string(), expected);
            let next = value.next_change_at_ms.unwrap();
            assert_eq!(
                RelativeTime::until_reset(Some(reset), next - 1).to_string(),
                expected
            );
            assert_ne!(
                RelativeTime::until_reset(Some(reset), next).to_string(),
                expected
            );
        }
        let due = RelativeTime::until_reset(Some(now), now);
        assert_eq!(due.to_string(), "due");
        assert_eq!(due.next_change_at_ms, None);
        assert_eq!(RelativeTime::until_reset(None, now).to_string(), "unknown");
    }

    #[test]
    fn age_uses_original_observation_and_never_treats_clock_skew_as_fresh() {
        let observed = DAY;
        let now = observed + HOUR + 5 * MINUTE + 12_345;
        let age = RelativeTime::observation_age(observed, now);
        assert_eq!(age.to_string(), "1h 5m");
        let next = age.next_change_at_ms.unwrap();
        assert_eq!(
            RelativeTime::observation_age(observed, next - 1).to_string(),
            "1h 5m"
        );
        assert_eq!(
            RelativeTime::observation_age(observed, next).to_string(),
            "1h 6m"
        );
        assert_eq!(
            RelativeTime::observation_age(now + 1000, now).to_string(),
            "unknown"
        );
        assert_eq!(
            RelativeTime::observation_age(0, now).next_change_at_ms,
            None
        );
    }
}
