//! The persisted glass appearance preference behind the shared `Appearance` Slint global.

use anyhow::{Context, Result};
use bkpr_mobile_preview::{Appearance, ForegroundPane};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, channel},
    thread,
};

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
}

/// The glass tunables' ranges.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranges {
    /// Backdrop blur standard deviation in logical pixels.
    pub blur: Range,
    /// Tint opacity as a percentage of the default glass tint.
    pub tint_percent: Range,
}

impl Ranges {
    fn of(global: &Appearance<'_>) -> Self {
        Self {
            blur: Range {
                minimum: global.get_blur_minimum(),
                maximum: global.get_blur_maximum(),
                step: global.get_blur_step(),
                default: global.get_blur_default(),
            },
            tint_percent: Range {
                minimum: global.get_tint_minimum(),
                maximum: global.get_tint_maximum(),
                step: global.get_tint_step(),
                default: global.get_tint_default(),
            },
        }
    }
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

    fn read(global: &Appearance<'_>) -> Self {
        Self {
            glass: global.get_glass(),
            blur: global.get_blur(),
            tint_percent: global.get_tint_percent(),
        }
    }

    fn apply(&self, global: &Appearance<'_>) {
        global.set_glass(self.glass);
        global.set_blur(self.blur);
        global.set_tint_percent(self.tint_percent);
    }
}

/// Loads the glass preference at `path` into `view` and saves each committed Settings change
/// there.
///
/// Saves run on a worker that lives as long as the window's Settings callback and writes only the
/// latest pending preference. A failed write is shown in Settings and never retried on its own.
///
/// # Errors
/// Fails only when the save worker cannot start.
pub fn bind_appearance(view: &ForegroundPane, path: PathBuf) -> Result<()> {
    let global = view.global::<Appearance>();
    let ranges = Ranges::of(&global);
    GlassPreference::load(&path, &ranges).apply(&global);
    let (saves, pending) = channel();
    let status = view.as_weak();
    thread::Builder::new()
        .name("bkpr-appearance".into())
        .spawn(move || {
            save_latest(&path, &pending, |message| {
                let _ = status
                    .upgrade_in_event_loop(move |view| view.set_appearance_status(message.into()));
            });
        })
        .context("starting the appearance worker")?;
    let weak = view.as_weak();
    view.on_appearance_changed(move || {
        let Some(view) = weak.upgrade() else { return };
        let preference = GlassPreference::read(&view.global::<Appearance>());
        if saves.send(preference).is_err() {
            view.set_appearance_status("Could not save appearance: storage stopped.".into());
        }
    });
    Ok(())
}

/// Saves the latest queued preference until the queue closes, reporting each outcome as a
/// Settings status (empty after a successful write).
fn save_latest(path: &Path, pending: &Receiver<GlassPreference>, report: impl Fn(String)) {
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
    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::{
        cell::RefCell,
        os::unix::fs::PermissionsExt,
        rc::Rc,
        time::{Duration, Instant},
    };

    // Hand-written ranges for the pure clamp tests; the binding test reads the real ones.
    const RANGES: Ranges = Ranges {
        blur: Range {
            minimum: 1.0,
            maximum: 24.0,
            step: 0.5,
            default: 8.0,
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
        assert_eq!(RANGES.blur.clamp(f32::NAN), 8.0);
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

    struct Headless;

    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    fn stored(path: &Path, ranges: &Ranges, expected: GlassPreference) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while GlassPreference::load(path, ranges) != expected {
            assert!(Instant::now() < deadline, "{expected:?} was not saved");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn binding_restores_and_persists_committed_changes() {
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("appearance.json");
        let view = ForegroundPane::new().unwrap();
        let global = view.global::<Appearance>();
        let ranges = Ranges::of(&global);
        let stored_blur = ranges.blur.minimum + 2.2 * ranges.blur.step;
        std::fs::write(
            &path,
            serde_json::json!({
                "glass": false,
                "blur": stored_blur,
                "tint_percent": ranges.tint_percent.maximum * 2.0,
            })
            .to_string(),
        )
        .unwrap();

        bind_appearance(&view, path.clone()).unwrap();
        let restored = GlassPreference {
            glass: false,
            blur: ranges.blur.minimum + 2.0 * ranges.blur.step,
            tint_percent: ranges.tint_percent.maximum,
        };
        assert_eq!(GlassPreference::read(&global), restored);

        let committed = GlassPreference {
            glass: true,
            blur: ranges.blur.maximum,
            tint_percent: ranges.tint_percent.minimum,
        };
        committed.apply(&global);
        view.invoke_appearance_changed();
        stored(&path, &ranges, committed);

        global.invoke_reset();
        view.invoke_appearance_changed();
        stored(&path, &ranges, GlassPreference::defaults(&ranges));
    }
}
