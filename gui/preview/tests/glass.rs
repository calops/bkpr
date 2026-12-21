#![cfg(target_os = "linux")]

mod common;
mod fixture {
    include!(concat!(env!("OUT_DIR"), "/glass-fixture.rs"));

    use crate::common::Runtime;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel};

    const W: u32 = 400;
    const H: u32 = 900;

    pub struct Harness {
        pub fixture: GlassFixture,
        pub runtime: Runtime,
        pub pixels: Vec<Rgb8Pixel>,
    }

    impl Harness {
        pub fn new() -> Self {
            let runtime = Runtime::new();
            let fixture = GlassFixture::new().unwrap();
            runtime.surface.set_size(PhysicalSize::new(W, H));
            fixture.show().unwrap();
            let mut harness = Self {
                fixture,
                runtime,
                pixels: vec![Rgb8Pixel::new(0, 0, 0); (W * H) as usize],
            };
            harness.settle();
            harness
        }

        pub fn settle(&mut self) {
            for _ in 0..40 {
                self.runtime.advance(16);
                self.runtime.surface.draw_if_needed(|renderer| {
                    let _ = renderer.render(&mut self.pixels, W as usize);
                });
            }
        }

        /// Writes the frame as a PPM into `$BKPR_GLASS_SNAPSHOTS`, when set, for inspection.
        pub fn dump(&self, name: &str) {
            let Some(directory) = std::env::var_os("BKPR_GLASS_SNAPSHOTS") else {
                return;
            };
            let mut out = format!("P6\n{W} {H}\n255\n").into_bytes();
            for pixel in &self.pixels {
                out.extend([pixel.r, pixel.g, pixel.b]);
            }
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{name}.ppm")),
                out,
            )
            .unwrap();
        }

        pub fn pixel(&self, x: u32, y: u32) -> Rgb8Pixel {
            self.pixels[(y * W + x) as usize]
        }

        pub fn click(&mut self, x: f32, y: f32) {
            self.runtime.click(self.fixture.window(), x, y);
            self.settle();
        }

        pub fn drag(&mut self, from: f32, to: f32, y: f32) {
            let window = self.fixture.window();
            let at = |x| LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerPressed {
                position: at(from),
                button: PointerEventButton::Left,
            });
            self.runtime.advance(16);
            for step in 1..=8 {
                let x = from + (to - from) * step as f32 / 8.0;
                window.dispatch_event(WindowEvent::PointerMoved { position: at(x) });
                self.runtime.advance(16);
            }
            window.dispatch_event(WindowEvent::PointerReleased {
                position: at(to),
                button: PointerEventButton::Left,
            });
            self.settle();
        }

        /// Rests a finger on `(x, y)`, then scrolls the page vertically by `dy`.
        pub fn hold_then_scroll(&mut self, x: f32, y: f32, dy: f32) {
            let window = self.fixture.window();
            window.dispatch_event(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            self.runtime.advance(200);
            for step in 1..=8 {
                let position = LogicalPosition::new(x, y + dy * step as f32 / 8.0);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                self.runtime.advance(16);
            }
            window.dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x, y + dy),
                button: PointerEventButton::Left,
            });
            self.settle();
        }

        pub fn ranges(&self) -> [(f32, f32, f32); 2] {
            let global = self.fixture.global::<Appearance>();
            [
                (
                    global.get_blur_minimum(),
                    global.get_blur_maximum(),
                    global.get_blur_step(),
                ),
                (
                    global.get_tint_minimum(),
                    global.get_tint_maximum(),
                    global.get_tint_step(),
                ),
            ]
        }

        pub fn appearance(&self) -> (bool, f32, f32) {
            let global = self.fixture.global::<Appearance>();
            (
                global.get_glass(),
                global.get_blur(),
                global.get_tint_percent(),
            )
        }
    }

    // Probes over the red backdrop: glass, the modal's scrim beside its panel, and the toast face.
    const GLASS: (u32, u32) = (80, 40);
    const SCRIM: (u32, u32) = (163, 3);
    const TOAST: (u32, u32) = (330, 40);
    // Settings controls in window coordinates (the page starts 80 px down).
    const SWITCH: (f32, f32) = (200.0, 212.0);
    const BLUR_Y: f32 = 318.0;
    const TINT_Y: f32 = 387.0;
    const TRACK: (f32, f32) = (45.0, 355.0);
    const RESET: (f32, f32) = (85.0, 472.0);
    const BLUR: usize = 0;
    const TINT: usize = 1;

    // Production glass before this setting existed: tint, glass shadow, scrim and toast alpha.
    fn production(dark: bool) -> (f32, f32, f32, f32) {
        if dark {
            (0.68, 0.44, 0.62, 0.94)
        } else {
            (0.73, 0.15, 0.36, 0.94)
        }
    }

    const RED: [i32; 3] = [255, 0, 0];

    fn rgb(color: slint::Color) -> [i32; 3] {
        [
            color.red().into(),
            color.green().into(),
            color.blue().into(),
        ]
    }

    fn over(face: [i32; 3], alpha: f32, under: [i32; 3]) -> [i32; 3] {
        std::array::from_fn(|i| {
            (face[i] as f32 * alpha + under[i] as f32 * (1.0 - alpha)).round() as i32
        })
    }

    fn assert_near(actual: Rgb8Pixel, expected: [i32; 3], what: &str) {
        let actual = [
            i32::from(actual.r),
            i32::from(actual.g),
            i32::from(actual.b),
        ];
        assert!(
            actual.iter().zip(expected).all(|(a, e)| (a - e).abs() <= 2),
            "{what}: {actual:?} != {expected:?}"
        );
    }

    fn assert_opaque(probe: Rgb8Pixel, what: &str) {
        assert!(
            probe.r.abs_diff(probe.g) <= 2 && probe.g.abs_diff(probe.b) <= 2,
            "{what}: red shows through: {probe:?}"
        );
    }

    impl Harness {
        /// The x coordinate of `value` on slider `which`.
        fn x(&self, which: usize, value: f32) -> f32 {
            let (minimum, maximum, _) = self.ranges()[which];
            TRACK.0 + (value - minimum) / (maximum - minimum) * (TRACK.1 - TRACK.0)
        }

        /// The red backdrop under glass's own drop shadow, which the translucent face shows.
        fn shadowed(&self) -> [i32; 3] {
            over([0; 3], production(self.fixture.get_dark()).1, RED)
        }

        fn glass_face(&self, opacity: f32) -> [i32; 3] {
            over(rgb(self.fixture.get_canvas()), opacity, self.shadowed())
        }
    }

    fn defaults_keep_the_production_glass() {
        let harness = Harness::new();
        harness.dump("default");
        let (tint, _, scrim, toast) = production(harness.fixture.get_dark());
        let global = harness.fixture.global::<Appearance>();
        assert_eq!(
            harness.appearance(),
            (true, global.get_blur_default(), global.get_tint_default())
        );
        assert_eq!(harness.fixture.get_sample_blur(), 4.0);
        assert_eq!(harness.fixture.get_glass_opacity(), tint);
        assert_near(
            harness.pixel(GLASS.0, GLASS.1),
            harness.glass_face(tint),
            "glass",
        );
        assert_near(
            harness.pixel(SCRIM.0, SCRIM.1),
            over([0; 3], scrim, RED),
            "scrim",
        );
        let ink = rgb(harness.fixture.get_ink());
        assert_near(
            harness.pixel(TOAST.0, TOAST.1),
            over(ink, toast, RED),
            "toast",
        );
    }

    fn glass_off_is_solid_and_keeps_disabled_tunables() {
        let mut harness = Harness::new();
        let blur = harness.appearance().1 + 4.0;
        harness.drag(
            harness.x(BLUR, harness.appearance().1),
            harness.x(BLUR, blur),
            BLUR_Y,
        );
        assert_eq!(harness.appearance().1, blur);
        harness.click(SWITCH.0, SWITCH.1);
        let tint = harness.appearance().2;
        assert_eq!(harness.appearance(), (false, blur, tint));
        assert_eq!(harness.fixture.get_commits(), 2);
        assert_eq!(harness.fixture.get_sample_blur(), 0.0, "no backdrop blur");
        assert_eq!(
            harness.fixture.get_sample_shadow().alpha(),
            0,
            "no glass shadow"
        );
        harness.dump("glass-off");
        assert_near(
            harness.pixel(GLASS.0, GLASS.1),
            rgb(harness.fixture.get_canvas()),
            "solid glass",
        );
        for (probe, what) in [(GLASS, "glass"), (SCRIM, "scrim"), (TOAST, "toast")] {
            assert_opaque(harness.pixel(probe.0, probe.1), what);
        }
        assert_near(
            harness.pixel(TOAST.0, TOAST.1),
            rgb(harness.fixture.get_ink()),
            "solid toast",
        );

        // Disabled sliders keep their values and ignore touch.
        let (lower, upper) = (harness.x(BLUR, blur), TRACK.1);
        harness.drag(lower, TRACK.0, BLUR_Y);
        harness.click(upper, TINT_Y);
        assert_eq!(harness.appearance(), (false, blur, tint));
        assert_eq!(harness.fixture.get_commits(), 2);

        harness.click(SWITCH.0, SWITCH.1);
        assert_eq!(harness.appearance(), (true, blur, tint));
        assert_eq!(harness.fixture.get_sample_blur(), blur);
        // The same touches act once glass is on again.
        harness.drag(lower, TRACK.0, BLUR_Y);
        harness.click(upper, TINT_Y);
        let [(blur_minimum, ..), (_, tint_maximum, _)] = harness.ranges();
        assert_eq!(harness.appearance(), (true, blur_minimum, tint_maximum));
    }

    fn sliders_apply_live_within_bounds_and_reset_restores_defaults() {
        let mut harness = Harness::new();
        let [
            (blur_minimum, _, blur_step),
            (tint_minimum, tint_maximum, _),
        ] = harness.ranges();
        let (blur, tint_percent) = (harness.appearance().1, harness.appearance().2);
        harness.drag(harness.x(BLUR, blur), TRACK.0 - 30.0, BLUR_Y);
        assert_eq!(
            harness.appearance().1,
            blur_minimum,
            "blur stops at its minimum"
        );
        let snapped = blur_minimum + 5.0 * blur_step;
        harness.click(harness.x(BLUR, snapped - 0.2 * blur_step), BLUR_Y);
        assert_eq!(harness.appearance().1, snapped, "blur snaps to its step");
        assert_eq!(harness.fixture.get_sample_blur(), snapped);

        harness.drag(harness.x(TINT, tint_percent), TRACK.1 + 30.0, TINT_Y);
        assert_eq!(harness.appearance().2, tint_maximum);
        let cap = harness.fixture.global::<Appearance>().get_tint_cap();
        let (tint, ..) = production(harness.fixture.get_dark());
        let tuned = (tint * tint_maximum / 100.0).min(cap);
        assert_eq!(harness.fixture.get_glass_opacity(), tuned, "tint is capped");
        harness.dump("tuned");
        assert_near(
            harness.pixel(GLASS.0, GLASS.1),
            harness.glass_face(tuned),
            "denser glass",
        );
        harness.click(harness.x(TINT, tint_minimum), TINT_Y);
        assert_eq!(harness.appearance().2, tint_minimum);
        assert!((harness.fixture.get_glass_opacity() - tint * tint_minimum / 100.0).abs() < 1e-6);
        assert_eq!(harness.fixture.get_commits(), 4);

        // Pressing the current value commits nothing.
        harness.click(harness.x(TINT, tint_minimum), TINT_Y);
        assert_eq!(harness.fixture.get_commits(), 4);

        harness.click(RESET.0, RESET.1);
        assert_eq!(harness.appearance(), (true, blur, tint_percent));
        assert_eq!(harness.fixture.get_commits(), 5);
        assert_near(
            harness.pixel(GLASS.0, GLASS.1),
            harness.glass_face(tint),
            "reset glass",
        );
    }

    fn scrolling_from_a_slider_restores_its_value() {
        let mut harness = Harness::new();
        let blur = harness.appearance().1;
        harness.hold_then_scroll(TRACK.1 - 10.0, BLUR_Y, -60.0);
        assert_eq!(
            harness.appearance().1,
            blur,
            "the scroll gesture is not a slider edit"
        );
        assert_eq!(harness.fixture.get_commits(), 0);
    }

    // One Slint platform per test binary: run the scenarios on one thread.
    #[test]
    fn glass_settings() {
        defaults_keep_the_production_glass();
        glass_off_is_solid_and_keeps_disabled_tunables();
        sliders_apply_live_within_bounds_and_reset_restores_defaults();
        scrolling_from_a_slider_restores_its_value();
    }
}
