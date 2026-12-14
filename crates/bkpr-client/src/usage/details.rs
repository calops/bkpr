use super::{Clock, DisplayRow, window_caption};
use crate::metadata::clean;
use bkpr_protocol::usage::{UsageUnit, UsageWindow};
use bkpr_tui_framework::{Role, text_width, window::wrap_cells};
use time::OffsetDateTime;

/// Append the native facts for one window; the caller sets emphasis and refreshes its clock.
pub(super) fn quota_rows(
    rows: &mut Vec<DisplayRow>,
    window: &UsageWindow,
    columns: u16,
    role: Role,
    severity: Role,
) {
    let label = clean(&window.label);
    let unit = match &window.unit {
        UsageUnit::Fraction {} => "%",
        UsageUnit::Tokens {} => "tokens",
        UsageUnit::Requests {} => "requests",
        UsageUnit::Credits {} => "credits",
        UsageUnit::Resets {} => "resets",
        UsageUnit::Currency { code } => code,
        UsageUnit::Other { label } => label,
    };
    let unit = clean(unit);
    let number = |value| native_number(value, matches!(window.unit, UsageUnit::Fraction {}));
    let primary = window
        .used
        .map(|value| (value, "used"))
        .or_else(|| window.remaining.map(|value| (value, "left")));
    let value = match (primary, window.limit) {
        (Some((value, kind)), Some(limit)) => {
            format!("{}/{} {unit} {kind}", number(value), number(limit))
        }
        (Some((value, kind)), None) => format!("{} {unit} {kind}", number(value)),
        (None, Some(limit)) => format!("{} {unit} limit", number(limit)),
        (None, None) => "Unknown usage".into(),
    };
    aligned(rows, &label, &value, columns, role);

    let (mut countdown, deadline) = if matches!(window.unit, UsageUnit::Resets {}) {
        let at = window.next_expiry_at_ms;
        let mut row = DisplayRow::text("Next expiry", "", role);
        row.clock = Some(Clock::Expiry(at));
        (row, at)
    } else {
        let at = window.resets_at_ms;
        let mut row = DisplayRow::text("", "", role);
        row.clock = Some(Clock::Reset(at));
        row.fraction = window.used_fraction();
        (row, at)
    };
    countdown.gauge_role = severity;
    rows.push(countdown);
    if let Some(at) = deadline {
        absolute_time(rows, at, columns, role);
    }

    if window.id != window.label {
        aligned(rows, "ID", &clean(&window.id), columns, Role::Muted);
    }
    if window.duration_seconds.is_some() {
        let duration = window_caption(window);
        if duration != label && duration != window.id {
            aligned(rows, "Duration", &duration, columns, Role::Muted);
        }
    }
    if let (Some(_), Some(remaining)) = (window.used, window.remaining) {
        aligned(
            rows,
            "Remaining",
            &format!("{} {unit}", number(remaining)),
            columns,
            role,
        );
    }
    if let Some(limited) = window.limited {
        aligned(
            rows,
            "Limit",
            if limited { "Limited" } else { "Not limited" },
            columns,
            role,
        );
    }
    for note in &window.notes {
        if columns == 0 {
            rows.push(DisplayRow::text(clean(note), "", Role::Muted));
        } else {
            rows.extend(
                wrap_cells(note, columns).map(|line| DisplayRow::text(line, "", Role::Muted)),
            );
        }
    }
}

/// Append one label/value pair, wrapping either field rather than clipping native facts.
pub(super) fn aligned(
    rows: &mut Vec<DisplayRow>,
    label: &str,
    value: &str,
    columns: u16,
    role: Role,
) {
    if fits(label, value, columns) {
        rows.push(DisplayRow::text(label, value, role));
    } else {
        rows.extend(wrap_cells(label, columns).map(|line| DisplayRow::text(line, "", role)));
        rows.extend(wrap_cells(value, columns).map(|line| DisplayRow::text("", line, role)));
    }
}

fn fits(label: &str, value: &str, columns: u16) -> bool {
    columns == 0
        || text_width(label)
            + text_width(value)
            + usize::from(!label.is_empty() && !value.is_empty())
            <= usize::from(columns)
}

fn absolute_time(rows: &mut Vec<DisplayRow>, at_ms: u64, columns: u16, role: Role) {
    let Ok(at) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000) else {
        aligned(rows, "Unix ms", &at_ms.to_string(), columns, role);
        return;
    };
    let date = at.date().to_string();
    let time = format!(
        "{:02}:{:02}:{:02}.{:03}",
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    );
    let label = "At (UTC)";
    if columns == 0 || label.len() + date.len() + time.len() + 2 <= usize::from(columns) {
        rows.push(DisplayRow::text(label, format!("{date} {time}"), role));
    } else {
        aligned(rows, label, &date, columns, role);
        aligned(rows, "", &time, columns, role);
    }
}

fn native_number(value: f64, percent: bool) -> String {
    if !percent {
        return if value != 0.0 && !(0.0001..1e16).contains(&value.abs()) {
            format!("{value:e}")
        } else {
            value.to_string()
        };
    }

    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value == 0.0 {
        return format!("{sign}0");
    }
    // Shift the shortest native decimal rather than rounding or multiplying the binary float.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific notation");
    let exponent = exponent.parse::<i32>().expect("scientific exponent") + 2;
    if !(-4..=12).contains(&exponent) {
        return format!("{sign}{mantissa}e{exponent}");
    }
    let mut digits = mantissa.to_owned();
    digits.retain(|c| c != '.');
    let point = exponent + 1;
    if point <= 0 {
        format!("{sign}0.{:0>width$}{digits}", "", width = (-point) as usize)
    } else {
        let point = point as usize;
        if point >= digits.len() {
            format!("{sign}{digits:0<point$}")
        } else {
            format!("{sign}{}.{}", &digits[..point], &digits[point..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_details_preserve_native_quantities_scope_and_absolute_reset() {
        let window = UsageWindow {
            id: "shared-project".into(),
            label: "Project quota".into(),
            unit: UsageUnit::Fraction {},
            used: Some(0.292345),
            remaining: Some(-0.005),
            limit: Some(1.0),
            resets_at_ms: Some(1_704_067_200_123),
            duration_seconds: None,
            notes: vec!["Applies only to shared project models".into()],
            limited: Some(false),
            next_expiry_at_ms: None,
            observed_at_ms: None,
        };
        let mut rows = Vec::new();
        quota_rows(&mut rows, &window, 20, Role::Base, Role::Warning);
        let text = rows
            .iter()
            .map(|row| format!("{} {}", row.label, row.value).trim().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        for native_fact in [
            "29.2345/100 % used",
            "At (UTC) 2024-01-01 00:00:00.123",
            "Remaining -0.5 %",
            "ID shared-project",
            "Not limited",
            "Applies only to shared project models",
        ] {
            assert!(text.contains(native_fact), "missing {native_fact}: {text}");
        }
        assert!(rows.iter().all(|row| fits(&row.label, &row.value, 20)));
    }
}
