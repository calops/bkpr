//! Frame cost of the example card, and one image per stage: bench OUT_DIR
use bkpr_widget_host::Widget;
use std::{
    io::Write,
    time::{Duration, Instant},
};

fn main() {
    let out = std::env::args().nth(1).expect("output directory");
    let (w, h) = (720, 336);
    let start = Instant::now();
    let mut widget = Widget::new(include_str!("../fixture/ci-card.psychoscript"));
    widget.resize((w, h), 1.5, w as f32 / 1.5);
    let run = |widget: &mut Widget, name: &str, frames: usize| {
        let (mut times, mut area) = (Vec::new(), 0u64);
        for _ in 0..frames {
            let at = Instant::now();
            let painted = widget.frame(Duration::from_millis(33)).unwrap().unwrap();
            times.push(at.elapsed());
            area += painted
                .dirty
                .iter()
                .map(|r| u64::from(r[2] - r[0]) * u64::from(r[3] - r[1]))
                .sum::<u64>();
        }
        let first = times[0];
        times.sort();
        println!(
            "{name}: first {first:?} median {:?} max {:?}, {} px/frame of {}",
            times[frames / 2],
            times[frames - 1],
            area / frames as u64,
            w * h
        );
        let mut rgba = Vec::new();
        widget.copy_rgba([0, 0, w, h], &mut rgba);
        std::fs::File::create(format!("{out}/{name}.rgba"))
            .unwrap()
            .write_all(&rgba)
            .unwrap();
    };
    run(&mut widget, "start", 30);
    println!("ready after {:?}", start.elapsed());
    run(&mut widget, "steady", 60);
    widget.pointer_down(300, 145);
    widget.pointer_up(300, 145);
    run(&mut widget, "open", 6);
    run(&mut widget, "opened", 30);
    widget.pointer_down(620, 42);
    widget.pointer_up(620, 42);
    run(&mut widget, "rerun", 30);
}
