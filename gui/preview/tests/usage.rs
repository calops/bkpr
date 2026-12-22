#![cfg(target_os = "linux")]

mod common;
mod fixture {
    include!(concat!(env!("OUT_DIR"), "/usage-fixture.rs"));
}

use common::{Runtime, rows};
use fixture::*;
use slint::{Color, ComponentHandle, PhysicalSize, Rgb8Pixel};

struct Harness {
    fixture: UsageFixture,
    runtime: Runtime,
    width: u32,
    height: u32,
    pixels: Vec<Rgb8Pixel>,
}

impl Harness {
    fn new(width: u32, height: u32, dark: bool) -> Self {
        let runtime = Runtime::new();
        let fixture = UsageFixture::new().unwrap();
        fixture.global::<Appearance>().invoke_reset();
        fixture.set_dark(dark);
        fixture.set_accounts(rows(tiles()));
        fixture.set_details(rows(sources()));
        fixture.set_requirements(rows(vec![UsageRequirementRow {
            source: "Omp · Pane legacy · Launch old".into(),
            message: "Usage requires Omp 2.0.0 or later\nReported version: unknown".into(),
            muted: false,
        }]));
        runtime.surface.set_size(PhysicalSize::new(width, height));
        fixture.show().unwrap();
        let mut harness = Self {
            fixture,
            runtime,
            width,
            height,
            pixels: vec![Rgb8Pixel::new(0, 0, 0); (width * height) as usize],
        };
        harness.settle();
        harness
    }

    fn settle(&mut self) {
        self.step(40);
    }

    fn step(&mut self, frames: usize) {
        for _ in 0..frames {
            self.runtime.advance(16);
            self.runtime.surface.draw_if_needed(|renderer| {
                let _ = renderer.render(&mut self.pixels, self.width as usize);
            });
        }
    }

    fn click(&mut self, x: f32, y: f32) {
        self.runtime.click(self.fixture.window(), x, y);
        self.settle();
    }

    fn tile_center(&self, index: usize) -> (f32, f32) {
        let (x, y, w, h) = self.tile(index);
        (x + w / 2.0, y + h / 2.0)
    }

    fn tile(&self, index: usize) -> (f32, f32, f32, f32) {
        let f = &self.fixture;
        let columns = f.get_columns() as usize;
        let (w, h) = (f.get_tile_width(), f.get_tile_height());
        (
            f.get_origin_x() + (index % columns) as f32 * (w + 8.0),
            f.get_origin_y() + (index / columns) as f32 * (h + 8.0),
            w,
            h,
        )
    }

    /// The most separate runs of `color` on any pixel row of a tile.
    fn tile_runs(&self, index: usize, color: Color) -> usize {
        let (x, y, w, h) = self.tile(index);
        let target = Rgb8Pixel::new(color.red(), color.green(), color.blue());
        (y as u32..(y + h) as u32)
            .map(|row| {
                let hits = (x as u32..(x + w) as u32)
                    .map(|column| self.pixels[(row * self.width + column) as usize] == target);
                hits.fold((0, false), |(runs, inside), hit| {
                    (runs + usize::from(hit && !inside), hit)
                })
                .0
            })
            .max()
            .unwrap_or_default()
    }

    fn pixel(&self, x: f32, y: f32) -> Rgb8Pixel {
        self.pixels[(y as u32 * self.width + x as u32) as usize]
    }

    fn tile_has(&self, index: usize, color: Color) -> bool {
        let (x, y, w, h) = self.tile(index);
        let target = Rgb8Pixel::new(color.red(), color.green(), color.blue());
        (y as u32..(y + h) as u32)
            .flat_map(|row| (x as u32..(x + w) as u32).map(move |column| (column, row)))
            .any(|(column, row)| self.pixels[(row * self.width + column) as usize] == target)
    }

    /// Writes the frame as a PPM into `$BKPR_USAGE_SNAPSHOTS`, when set, for inspection.
    fn dump(&self, name: &str) {
        let Some(directory) = std::env::var_os("BKPR_USAGE_SNAPSHOTS") else {
            return;
        };
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        for pixel in &self.pixels {
            out.extend([pixel.r, pixel.g, pixel.b]);
        }
        std::fs::write(
            std::path::Path::new(&directory).join(format!("{name}.ppm")),
            out,
        )
        .unwrap();
    }
}

fn window(
    label: &str,
    fraction: Option<f32>,
    level: UsageLevel,
    limit: UsageLimitState,
) -> UsageWindowRow {
    UsageWindowRow {
        id: label.into(),
        label: label.into(),
        value: fraction.map_or_else(
            || "5 resets left".into(),
            |f| format!("{:.0}%", f * 100.0).into(),
        ),
        amounts: fraction.map_or_else(
            || "Usage unknown · 5 resets remaining".into(),
            |f| format!("{:.0}% used", f * 100.0).into(),
        ),
        reset: "Resets in 2h".into(),
        age: "Quantity observed 10m ago".into(),
        show_gauge: fraction.is_some(),
        fraction: fraction.unwrap_or_default(),
        counted: fraction.is_none(),
        sections: 5,
        level,
        native_limit: limit,
        ..Default::default()
    }
}

fn tile(
    provider: &str,
    brand: UsageBrand,
    account: &str,
    accent: i32,
    windows: Vec<UsageWindowRow>,
) -> UsageAccountRow {
    UsageAccountRow {
        provider_id: provider.to_lowercase().into(),
        provider: provider.into(),
        brand,
        monogram: provider[..1].into(),
        account: account.into(),
        accent,
        source: "Codex · Pane agent · Launch one".into(),
        status: "Live source · Observed 10m ago".into(),
        summary: format!("{provider} {account}").into(),
        windows: rows(windows),
        ..Default::default()
    }
}

fn tiles() -> Vec<UsageAccountRow> {
    use UsageLevel::{Danger, Normal, Warning};
    use UsageLimitState::{Limited, NotLimited, Unknown};
    vec![
        UsageAccountRow {
            sources_start: 0,
            sources_count: 2,
            ..tile(
                "OpenAI",
                UsageBrand::Openai,
                "",
                -1,
                vec![
                    window("Five-hour", Some(0.42), Normal, NotLimited),
                    window("Weekly", Some(0.8), Warning, Unknown),
                    window("Review", Some(0.95), Danger, Limited),
                    window(
                        "Banked resets",
                        None,
                        UsageLevel::Unknown,
                        UsageLimitState::Unknown,
                    ),
                ],
            )
        },
        tile(
            "Anthropic",
            UsageBrand::Anthropic,
            "Personal",
            0,
            vec![window("Sonnet weekly", Some(0.24), Normal, Unknown)],
        ),
        UsageAccountRow {
            status: "Unavailable: Native harness has not reported limits · Live source".into(),
            ..tile("Anthropic", UsageBrand::Anthropic, "Work", 1, Vec::new())
        },
        tile(
            "Gemini",
            UsageBrand::Generic,
            "",
            -1,
            vec![
                window("Daily", Some(0.1), Normal, Unknown),
                UsageWindowRow {
                    value: "0 resets left".into(),
                    amounts: "Usage unknown · 0 resets remaining".into(),
                    sections: 0,
                    ..window("Spent resets", None, UsageLevel::Unknown, Unknown)
                },
            ],
        ),
        tile(
            "Zed",
            UsageBrand::Generic,
            "",
            -1,
            vec![window("Monthly", Some(0.55), Normal, Unknown)],
        ),
    ]
}

fn sources() -> Vec<UsageAccountRow> {
    let first = tiles().remove(0);
    vec![
        UsageAccountRow {
            account: "Launch one".into(),
            ..first.clone()
        },
        UsageAccountRow {
            account: "Launch two".into(),
            ..first
        },
    ]
}

fn grid_columns_follow_the_width() {
    for (width, columns) in [(320, 2), (393, 3), (640, 4)] {
        let harness = Harness::new(width, 852, false);
        assert_eq!(harness.fixture.get_columns(), columns, "{width}px");
        let (x, _, w, h) = harness.tile(columns as usize - 1);
        assert!(x + w <= width as f32 - 16.0 + 0.5, "{width}px row fits");
        assert!(h >= 48.0, "touch target height");
        harness.dump(&format!("grid-{width}"));
    }
}

fn tapping_a_tile_grows_its_details_over_the_page_without_moving_it() {
    let mut harness = Harness::new(393, 852, false);
    let card = harness.fixture.get_next_card_y();
    let origin = (
        harness.fixture.get_origin_x(),
        harness.fixture.get_origin_y(),
    );
    let (tile_x, tile_y, ..) = harness.tile(4);
    let (x, y) = harness.tile_center(4);
    harness.click(x, y);
    assert_eq!(harness.fixture.get_open(), 4);
    assert_eq!(harness.fixture.get_openness(), 1.0);
    assert_eq!(
        harness.fixture.get_next_card_y(),
        card,
        "the page below stays put"
    );
    assert_eq!(
        (
            harness.fixture.get_origin_x(),
            harness.fixture.get_origin_y()
        ),
        origin
    );
    let f = &harness.fixture;
    assert_eq!(f.get_panel_y(), tile_y, "anchored at the tile's top");
    assert!(f.get_panel_x() <= tile_x && f.get_panel_x() >= 14.0);
    assert!(f.get_panel_x() + f.get_panel_width() <= 393.0 - 14.0);
    assert!(f.get_panel_y() + f.get_panel_height() <= 852.0 - 14.0);
    harness.dump("open-light");

    harness.fixture.set_open(-1);
    harness.step(6);
    let f = &harness.fixture;
    assert!(f.get_openness() > 0.0 && f.get_openness() < 1.0);
    assert_eq!(f.get_panel_y(), tile_y, "closes back into its own tile");
    assert!(f.get_panel_x() <= tile_x);
}

fn details_near_the_bottom_shift_up_to_stay_on_screen() {
    let mut harness = Harness::new(393, 300, false);
    let (x, y) = harness.tile_center(4);
    harness.click(x, y);
    let tile_y = harness.tile(4).1;
    let f = &harness.fixture;
    assert_eq!(f.get_open(), 4);
    assert!(f.get_panel_y() < tile_y, "moved up from the tile");
    assert!(f.get_panel_y() >= 14.0);
    assert!(f.get_panel_y() + f.get_panel_height() <= 300.0 - 14.0 + 0.5);
}

fn outside_taps_and_the_close_button_dismiss_without_opening_another_tile() {
    let mut harness = Harness::new(393, 852, false);
    let (x, y) = harness.tile_center(1);
    harness.click(x, y);
    assert_eq!(harness.fixture.get_open(), 1);
    harness.click(5.0, 845.0);
    assert_eq!(harness.fixture.get_open(), -1);
    assert_eq!(harness.fixture.get_closed_index(), 1);
    assert_eq!(harness.fixture.get_openness(), 0.0);

    harness.click(x, y);
    assert_eq!(harness.fixture.get_open(), 1);
    let f = &harness.fixture;
    let close = (
        f.get_panel_x() + f.get_panel_width() - 14.0 - 18.0,
        f.get_panel_y() + 10.0 + 18.0,
    );
    harness.click(close.0, close.1);
    assert_eq!(harness.fixture.get_open(), -1);
    drop(harness);

    let mut wide = Harness::new(640, 852, false);
    let (x, y) = wide.tile_center(3);
    wide.click(x, y);
    let (x, y) = wide.tile_center(0);
    assert!(x < wide.fixture.get_panel_x(), "tile 0 stays uncovered");
    wide.click(x, y);
    assert_eq!(wide.fixture.get_open(), -1, "the outside tap only closes");
}

fn reopening_resets_the_original_observation_view() {
    let mut harness = Harness::new(393, 852, false);
    harness.fixture.set_open(0);
    harness.settle();
    harness.fixture.set_showing_sources(true);
    harness.settle();
    harness.dump("open-sources");
    harness.fixture.set_open(-1);
    harness.settle();
    harness.fixture.set_open(0);
    harness.settle();
    assert!(!harness.fixture.get_showing_sources());

    harness.fixture.set_showing_sources(true);
    harness.fixture.set_open(1);
    harness.settle();
    assert!(
        harness.fixture.get_showing_sources(),
        "following an account to another index keeps the view"
    );
}

fn bars_use_severity_ink_and_unknown_or_unavailable_quotas_show_none() {
    for dark in [false, true] {
        let mut harness = Harness::new(393, 852, dark);
        let f = &harness.fixture;
        let (green, amber, error) = (f.get_green(), f.get_amber(), f.get_error());
        assert!(
            harness.tile_has(0, green) && harness.tile_has(0, amber) && harness.tile_has(0, error)
        );
        assert!(harness.tile_has(1, green) && !harness.tile_has(1, error));
        let info = f.get_info();
        assert_eq!(harness.tile_runs(0, info), 5, "one section per reset left");
        assert!(!harness.tile_has(3, info), "no resets left fills nothing");
        for color in [green, amber, error] {
            assert!(
                !harness.tile_has(2, color),
                "unavailable tile has no gauge ink"
            );
        }
        harness.dump(if dark { "grid-dark" } else { "grid-light" });
        harness.fixture.set_cached(true);
        harness.settle();
        for color in [green, amber, error, harness.fixture.get_info()] {
            assert!(!harness.tile_has(0, color), "cached bars are muted");
        }
    }
}

fn details_are_opaque_and_glass_off_hides_the_page_behind_them() {
    for dark in [false, true] {
        let mut harness = Harness::new(393, 852, dark);
        harness.fixture.set_open(2);
        harness.settle();
        let f = &harness.fixture;
        let inside = (
            f.get_panel_x() + 4.0,
            f.get_panel_y() + f.get_panel_height() - 4.0,
        );
        let behind = (30.0, f.get_next_card_y() + 60.0);
        assert!(
            behind.1 > f.get_panel_y() + f.get_panel_height(),
            "probe is outside the details"
        );
        let rgb = |color: Color| Rgb8Pixel::new(color.red(), color.green(), color.blue());
        let (face, backdrop) = (rgb(f.get_card_face()), rgb(f.get_backdrop()));
        assert_eq!(harness.pixel(inside.0, inside.1), face, "details are solid");
        let frosted = harness.pixel(behind.0, behind.1);
        assert!(
            frosted != face && frosted != backdrop,
            "glass frosts the page"
        );
        harness.dump(if dark {
            "open-dark"
        } else {
            "open-light-short"
        });
        harness.fixture.global::<Appearance>().set_glass(false);
        harness.settle();
        assert_eq!(harness.pixel(inside.0, inside.1), face);
        assert_eq!(
            harness.pixel(behind.0, behind.1),
            backdrop,
            "glass off is solid"
        );
        harness.dump(if dark {
            "open-dark-glass-off"
        } else {
            "open-light-glass-off"
        });
    }
}

// Slint's platform belongs to one thread, so the scenarios share one test.
#[test]
fn usage_grid_and_details() {
    grid_columns_follow_the_width();
    tapping_a_tile_grows_its_details_over_the_page_without_moving_it();
    details_near_the_bottom_shift_up_to_stay_on_screen();
    outside_taps_and_the_close_button_dismiss_without_opening_another_tile();
    reopening_resets_the_original_observation_view();
    bars_use_severity_ink_and_unknown_or_unavailable_quotas_show_none();
    details_are_opaque_and_glass_off_hides_the_page_behind_them();
}
