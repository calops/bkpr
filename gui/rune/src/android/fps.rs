//! The experiment APK's readout. A drawn frame counts once, regardless of its surface count.

use super::BRIDGE;
use std::cell::Cell;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_millis(250);
const IDLE: Duration = Duration::from_millis(650);

#[derive(Clone, Copy)]
struct Sample {
    start: Instant,
    last: Instant,
    intervals: u32,
}

/// One app's frame-rate samples, observed only when Rune already drew a frame.
pub(crate) struct Counter {
    enabled: bool,
    sample: Cell<Option<Sample>>,
}

impl Counter {
    /// Restore the preview switch before the first frame.
    pub(crate) fn new() -> Self {
        let enabled = BRIDGE.get().is_some_and(|bridge| {
            bridge.preview_fps_enabled().unwrap_or_else(|error| {
                eprintln!("bkpr-rune: reading FPS preference: {error}");
                true
            })
        });
        Self {
            enabled,
            sample: Cell::new(None),
        }
    }

    /// Whether this app shows its frame rate.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Change the switch and discard any measurement spanning the change.
    pub(crate) fn toggle(&mut self) {
        self.enabled = !self.enabled;
        self.sample.set(None);
        self.show(0, true);
    }

    /// Record one submission without asking Rune for another frame.
    pub(crate) fn drawn(&self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        let mut next = Sample {
            start: now,
            last: now,
            intervals: 0,
        };
        if let Some(previous) = self.sample.get()
            && now.duration_since(previous.last) < IDLE
        {
            let elapsed = now.duration_since(previous.start);
            let intervals = previous.intervals + 1;
            if elapsed >= WINDOW {
                self.show(
                    (f64::from(intervals) / elapsed.as_secs_f64()).round() as i32,
                    false,
                );
            } else {
                next.start = previous.start;
                next.intervals = intervals;
            }
        } else {
            self.show(0, false);
        }
        self.sample.set(Some(next));
    }

    fn show(&self, rate: i32, save: bool) {
        if let Some(bridge) = BRIDGE.get()
            && let Err(error) = bridge.preview_fps(self.enabled.then_some(rate), save)
        {
            eprintln!("bkpr-rune: showing FPS: {error}");
        }
    }
}
