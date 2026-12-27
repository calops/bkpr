//! The stored glass preference: its file schema, bounds and durable write.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    sync::mpsc::Receiver,
};

/// File name of the preference inside the app's files directory.
pub const FILE: &str = "appearance.json";

/// Largest preference file read; anything larger is treated as malformed.
const MAX_BYTES: u64 = 4096;

/// One bounded slider: its range, step grid and default, as the Slint global declares them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    /// Smallest value.
    pub minimum: f32,
    /// Largest value.
    pub maximum: f32,
    /// Snapping grid, counted from `minimum`.
    pub step: f32,
    /// Value used when nothing valid is stored.
    pub default: f32,
}

impl Range {
    /// `value` snapped to the step grid and clamped into the range; non-finite gives the default.
    pub fn clamp(&self, value: f32) -> f32 {
        if !value.is_finite() {
            return self.default;
        }
        let steps = if self.step > 0.0 {
            ((value - self.minimum) / self.step).round()
        } else {
            0.0
        };
        (self.minimum + steps * self.step).clamp(self.minimum, self.maximum)
    }

    /// Position of `value` along the range, `0.0..=1.0`.
    pub fn fraction(&self, value: f32) -> f32 {
        ((value - self.minimum) / (self.maximum - self.minimum)).clamp(0.0, 1.0)
    }

    /// The snapped value at `fraction` along the range.
    pub fn at(&self, fraction: f32) -> f32 {
        self.clamp(self.minimum + fraction.clamp(0.0, 1.0) * (self.maximum - self.minimum))
    }
}

/// The glass tunables' ranges.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranges {
    /// Backdrop blur standard deviation in logical pixels.
    pub blur: Range,
    /// Tint opacity as a percentage of the default glass tint.
    pub tint_percent: Range,
}

/// The stored glass preference.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlassPreference {
    /// Blurred translucent glass; `false` draws every glass surface solid.
    pub glass: bool,
    /// Backdrop blur standard deviation in logical pixels.
    pub blur: f32,
    /// Tint opacity as a percentage of the default glass tint.
    pub tint_percent: f32,
}

impl GlassPreference {
    /// The default appearance for `ranges`.
    pub fn defaults(ranges: &Ranges) -> Self {
        Self {
            glass: true,
            blur: ranges.blur.default,
            tint_percent: ranges.tint_percent.default,
        }
    }

    /// Every tunable snapped and clamped into `ranges`.
    pub fn clamped(self, ranges: &Ranges) -> Self {
        Self {
            glass: self.glass,
            blur: ranges.blur.clamp(self.blur),
            tint_percent: ranges.tint_percent.clamp(self.tint_percent),
        }
    }

    /// Reads the preference at `path`. A missing, irregular, oversized or malformed file gives
    /// the defaults; values are clamped into `ranges`.
    pub fn load(path: &Path, ranges: &Ranges) -> Self {
        let mut bytes = Vec::new();
        let regular = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file());
        let read =
            File::open(path).and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes));
        if !regular || read.is_err() || bytes.len() as u64 > MAX_BYTES {
            return Self::defaults(ranges);
        }
        serde_json::from_slice::<Self>(&bytes)
            .map_or_else(|_| Self::defaults(ranges), |stored| stored.clamped(ranges))
    }

    /// Atomically replaces the preference at `path` with a private file.
    ///
    /// # Errors
    /// Fails when the directory is missing or unwritable, or the file cannot be published.
    pub fn save(&self, path: &Path) -> Result<()> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let bytes = serde_json::to_vec(self).context("encoding the appearance preference")?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)
            .context("creating a temporary appearance file")?;
        temporary
            .write_all(&bytes)
            .context("writing the appearance preference")?;
        temporary
            .as_file()
            .sync_all()
            .context("syncing the appearance preference")?;
        temporary
            .persist(path)
            .context("publishing the appearance preference")?;
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .context("syncing the appearance directory")
    }
}

/// Saves the latest queued preference until the queue closes, reporting each outcome as a
/// Settings status (empty after a successful write).
pub fn save_latest(path: &Path, pending: &Receiver<GlassPreference>, report: impl Fn(String)) {
    while let Ok(mut preference) = pending.recv() {
        while let Ok(newer) = pending.try_recv() {
            preference = newer;
        }
        report(match preference.save(path) {
            Ok(()) => String::new(),
            Err(error) => format!("Could not save appearance: {error:#}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, os::unix::fs::PermissionsExt, sync::mpsc::channel};

    // Hand-written ranges for the pure clamp tests; the binding test reads the real ones.
    const RANGES: Ranges = Ranges {
        blur: Range {
            minimum: 1.0,
            maximum: 24.0,
            step: 0.5,
            default: 4.0,
        },
        tint_percent: Range {
            minimum: 40.0,
            maximum: 135.0,
            step: 5.0,
            default: 100.0,
        },
    };

    const TUNED: GlassPreference = GlassPreference {
        glass: false,
        blur: 3.5,
        tint_percent: 120.0,
    };

    #[test]
    fn preference_round_trips_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("appearance.json");
        TUNED.save(&path).unwrap();
        assert_eq!(GlassPreference::load(&path, &RANGES), TUNED);
        let replaced = GlassPreference {
            glass: true,
            ..TUNED
        };
        replaced.save(&path).unwrap();
        assert_eq!(GlassPreference::load(&path, &RANGES), replaced);
        let entries: Vec<_> = std::fs::read_dir(directory.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "no temporary file is left behind");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the preference is private");
    }

    #[test]
    fn missing_malformed_or_oversized_files_give_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("appearance.json");
        let defaults = GlassPreference::defaults(&RANGES);
        assert_eq!(GlassPreference::load(&path, &RANGES), defaults);
        assert_eq!(GlassPreference::load(directory.path(), &RANGES), defaults);
        for bytes in [
            b"{".as_slice(),
            b"[]",
            br#"{"glass":"no","blur":8,"tint_percent":100}"#,
            br#"{"glass":false}"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(GlassPreference::load(&path, &RANGES), defaults, "{bytes:?}");
        }
        let mut oversized = br#"{"glass":false,"blur":3,"tint_percent":100}"#.to_vec();
        oversized.resize(MAX_BYTES as usize + 1, b' ');
        std::fs::write(&path, oversized).unwrap();
        assert_eq!(GlassPreference::load(&path, &RANGES), defaults);
    }

    #[test]
    fn stored_values_are_snapped_and_clamped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("appearance.json");
        std::fs::write(
            &path,
            br#"{"glass":false,"blur":99,"tint_percent":12,"unknown":1}"#,
        )
        .unwrap();
        assert_eq!(
            GlassPreference::load(&path, &RANGES),
            GlassPreference {
                glass: false,
                blur: 24.0,
                tint_percent: 40.0,
            }
        );
        assert_eq!(RANGES.blur.clamp(7.74), 7.5);
        assert_eq!(RANGES.tint_percent.clamp(103.0), 105.0);
        assert_eq!(RANGES.blur.clamp(f32::NAN), 4.0);
    }

    #[test]
    fn worker_writes_only_the_latest_and_reports_failure_then_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("appearance.json");
        let defaults = GlassPreference::defaults(&RANGES);
        let statuses = RefCell::new(Vec::new());
        let run = |queued: &[GlassPreference]| {
            let (saves, pending) = channel();
            for preference in queued {
                saves.send(*preference).unwrap();
            }
            drop(saves);
            save_latest(&path, &pending, |status| statuses.borrow_mut().push(status));
        };

        run(&[defaults, TUNED]);
        assert_eq!(GlassPreference::load(&path, &RANGES), TUNED);
        assert_eq!(statuses.borrow().as_slice(), [String::new()]);

        let mut readonly = std::fs::metadata(directory.path()).unwrap().permissions();
        readonly.set_mode(0o500);
        std::fs::set_permissions(directory.path(), readonly.clone()).unwrap();
        run(&[defaults]);
        readonly.set_mode(0o700);
        std::fs::set_permissions(directory.path(), readonly).unwrap();
        let failure = statuses.borrow().last().unwrap().clone();
        assert!(
            failure.starts_with("Could not save appearance"),
            "{failure}"
        );
        assert_eq!(
            GlassPreference::load(&path, &RANGES),
            TUNED,
            "a failed write keeps the previous preference"
        );

        run(&[defaults]);
        assert_eq!(
            statuses.borrow().last().unwrap(),
            "",
            "success clears the error"
        );
        assert_eq!(GlassPreference::load(&path, &RANGES), defaults);
    }
}
