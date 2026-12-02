use super::Recording;
use bkpr_protocol::{Cell, Frame, scene_wire};
use web_time::Instant;

#[path = "recording_scene.rs"]
mod scene;
use scene::Presenter;

const INITIAL: &[u8] = include_bytes!("../fixtures/terminal-frame.bin");
const STEPS: &[u8] = include_bytes!("../fixtures/replay.steps");

struct Step {
    delta: &'static [u8],
    snapshot: &'static [u8],
}

fn next_scene(bytes: &mut &'static [u8]) -> &'static [u8] {
    let (length, rest) = bytes.split_first_chunk().expect("bundled scene length");
    let length = u32::from_le_bytes(*length) as usize;
    assert!(length > 0, "empty bundled scene");
    let (scene, rest) = rest.split_at_checked(length).expect("bundled scene bytes");
    *bytes = rest;
    scene
}

#[derive(Default)]
struct Reduced {
    revision: u64,
    frame: Option<Frame>,
    old_rows: Vec<*const Cell>,
}

impl Reduced {
    fn apply(&mut self, bytes: &[u8], index: i32, standalone: bool) -> (bool, bool) {
        let update = scene_wire::decode(bytes).expect("valid bundled scene");
        assert_eq!(update.revision, index as u64 + 1, "bundled scene revision");
        let replaces_grid = update.base_revision.is_none();
        assert!(!standalone || replaces_grid, "standalone bundled scene");
        self.old_rows.clear();
        let previous = self.frame.as_mut().map(|frame| {
            if !replaces_grid {
                // The decoder allocated each replacement while the previous rows were still
                // alive; unchanged rows keep their cell allocations through DecodedScene::apply.
                self.old_rows
                    .extend(frame.rows.iter().map(|row| row.cells.as_ptr()));
            }
            (frame.size, std::mem::take(&mut frame.placements))
        });
        update
            .apply(&mut self.revision, &mut self.frame)
            .expect("bundled scene baseline");
        let frame = self.frame.as_ref().unwrap();
        let replaces_draws = previous
            .is_none_or(|(size, placements)| size != frame.size || placements != frame.placements);
        (replaces_grid, replaces_draws)
    }
}

/// Time spent before frame presentation, and the work requested of the renderer.
#[derive(Default)]
pub(super) struct Stats {
    /// Target recording index.
    pub(super) index: i32,
    /// Scene decode, baseline application and any immutable resource recovery, in milliseconds.
    pub(super) decode_ms: f64,
    /// Slint model, property and texture projection, in milliseconds (not GPU frame latency).
    pub(super) project_ms: f64,
    /// Number of terminal rows whose glyph models were replaced or rebound.
    pub(super) invalidated_rows: usize,
    /// Number of new Slint images created from immutable pixel generations.
    pub(super) uploaded_textures: usize,
}

/// Offline scene player shared by the browser and native preview hosts.
pub(super) struct Replay {
    steps: Vec<Step>,
    reduced: Reduced,
    presenter: Presenter,
    index: Option<i32>,
    showing_reference: bool,
    stats: Stats,
}

impl Replay {
    /// Index the embedded snapshots and deltas without decoding their contents.
    pub(super) fn new() -> Self {
        let mut steps = Vec::new();
        let mut bytes = STEPS;
        while !bytes.is_empty() {
            steps.push(Step {
                delta: next_scene(&mut bytes),
                snapshot: next_scene(&mut bytes),
            });
        }
        Self {
            steps,
            reduced: Reduced::default(),
            presenter: Presenter::default(),
            index: None,
            showing_reference: false,
            stats: Stats::default(),
        }
    }

    /// Last valid index (zero is the initial frame).
    pub(super) fn last_index(&self) -> i32 {
        self.steps.len().try_into().expect("bundled scene count")
    }

    /// Measurements from the most recent request, including a no-op or a fresh reference paint.
    pub(super) fn stats(&self) -> &Stats {
        &self.stats
    }

    fn snapshot(&self, index: i32) -> &'static [u8] {
        if index == 0 {
            INITIAL
        } else {
            self.steps[index as usize - 1].snapshot
        }
    }

    /// Display a clamped recording index. Adjacent forward steps reduce the wire delta;
    /// reset and arbitrary seeks start at their standalone snapshots. Reference mode always
    /// paints fresh models and textures without changing the incremental baseline or cache.
    pub(super) fn show(&mut self, view: Recording<'_>, index: i32, reference: bool) {
        let index = index.clamp(0, self.last_index());
        let mut stats = Stats {
            index,
            ..Stats::default()
        };
        let snapshot = self.snapshot(index);
        if reference {
            let start = Instant::now();
            let mut reference = Reduced::default();
            reference.apply(snapshot, index, true);
            let frame = reference.frame.as_ref().unwrap();
            stats.decode_ms = elapsed_ms(start);

            let start = Instant::now();
            let mut presenter = Presenter::default();
            presenter.project(&view, frame, None, true, true, &mut stats);
            stats.project_ms = elapsed_ms(start);
        } else if self.index != Some(index) {
            let start = Instant::now();
            let stepping = self.index == Some(index - 1);
            let bytes = if stepping {
                self.steps[index as usize - 1].delta
            } else {
                snapshot
            };
            let (replaces_grid, replaces_draws) = self.reduced.apply(bytes, index, !stepping);
            let frame = self.reduced.frame.as_mut().unwrap();
            if replaces_draws && stepping && self.presenter.missing_images(frame) {
                // Seeking or bounded eviction can drop generations the recorded delta omitted.
                // The corresponding checkpoint supplies exact pixels without a second history.
                let resources = scene_wire::decode(snapshot).expect("bundled resource checkpoint");
                assert_eq!(resources.revision, self.reduced.revision);
                assert!(resources.base_revision.is_none());
                frame.images.extend_from_slice(resources.images());
            }
            stats.decode_ms = elapsed_ms(start);

            let start = Instant::now();
            let old_rows = (!replaces_grid).then_some(self.reduced.old_rows.as_slice());
            self.presenter.project(
                &view,
                frame,
                old_rows,
                replaces_draws,
                self.index.is_none() || self.showing_reference,
                &mut stats,
            );
            frame.images.clear();
            stats.project_ms = elapsed_ms(start);
            self.index = Some(index);
        } else if self.showing_reference {
            let start = Instant::now();
            let frame = self.reduced.frame.as_ref().unwrap();
            self.presenter.rebind(&view, frame);
            stats.invalidated_rows = frame.rows.len();
            stats.project_ms = elapsed_ms(start);
        }
        self.stats = stats;
        self.showing_reference = reference;
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}
