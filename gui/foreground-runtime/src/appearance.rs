//! The persisted glass appearance preference behind the shared `Appearance` Slint global.

use anyhow::{Context, Result};
use bkpr_mobile_core::appearance::{GlassPreference, Range, Ranges, save_latest};
use bkpr_mobile_preview::{Appearance, ForegroundPane};
use slint::ComponentHandle;
use std::{path::PathBuf, sync::mpsc::channel, thread};

fn ranges(global: &Appearance<'_>) -> Ranges {
    Ranges {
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

fn read(global: &Appearance<'_>) -> GlassPreference {
    GlassPreference {
        glass: global.get_glass(),
        blur: global.get_blur(),
        tint_percent: global.get_tint_percent(),
    }
}

fn apply(preference: GlassPreference, global: &Appearance<'_>) {
    global.set_glass(preference.glass);
    global.set_blur(preference.blur);
    global.set_tint_percent(preference.tint_percent);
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
    let ranges = ranges(&global);
    apply(GlassPreference::load(&path, &ranges), &global);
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
        let preference = read(&view.global::<Appearance>());
        if saves.send(preference).is_err() {
            view.set_appearance_status("Could not save appearance: storage stopped.".into());
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::{
        path::Path,
        rc::Rc,
        time::{Duration, Instant},
    };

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
        let ranges = super::ranges(&global);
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
        assert_eq!(read(&global), restored);

        let committed = GlassPreference {
            glass: true,
            blur: ranges.blur.maximum,
            tint_percent: ranges.tint_percent.minimum,
        };
        apply(committed, &global);
        view.invoke_appearance_changed();
        stored(&path, &ranges, committed);

        global.invoke_reset();
        view.invoke_appearance_changed();
        stored(&path, &ranges, GlassPreference::defaults(&ranges));
    }
}
