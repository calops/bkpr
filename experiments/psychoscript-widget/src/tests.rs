use super::*;
use std::time::Instant;

const STEP: Duration = Duration::from_millis(33);

fn settle(widget: &mut Widget, frames: usize) -> Vec<Painted> {
    (0..frames)
        .map(|_| widget.frame(STEP).unwrap().unwrap())
        .collect()
}

fn ready(source: &'static str) -> Widget {
    let mut widget = Widget::new(source);
    widget.resize((360, 240), 1.0, 360.0);
    widget
}

#[test]
fn a_press_reaches_the_script_and_animation_damages_only_its_rows() {
    let mut widget = ready(include_str!("../fixture/ci-card.psychoscript"));
    settle(&mut widget, 20);
    let steady = widget.frame(STEP).unwrap().unwrap();
    let area: u32 = steady
        .dirty
        .iter()
        .map(|r| (r[2] - r[0]) * (r[3] - r[1]))
        .sum();
    assert!((1..360 * 240 / 8).contains(&area), "{:?}", steady.dirty);
    widget.pointer_down(300, 28);
    widget.pointer_up(300, 28);
    let pressed: u32 = settle(&mut widget, 10)
        .iter()
        .flat_map(|painted| &painted.dirty)
        .filter(|r| r[1] < 30)
        .map(|r| (r[2] - r[0]) * (r[3] - r[1]))
        .sum();
    assert!(pressed > 0, "the button didn't change");
}

#[test]
fn a_still_widget_asks_for_no_more_frames() {
    let mut widget = ready(
        "const ui=require('@rune/ui');module.exports={render(){return ui.box({w:20,h:20,fill:ui.hex('#ffffff')})}}",
    );
    let last = settle(&mut widget, 30).pop().unwrap();
    assert!(last.dirty.is_empty() && last.next.is_none());
}

#[test]
fn the_script_picks_its_height_whatever_the_surface() {
    let source =
        "const ui=require('@rune/ui');module.exports={render(){return ui.box({w:'full',h:130})}}";
    let mut widget = Widget::new(source);
    for surface in [(360, 240), (360, 40), (180, 65)] {
        widget.resize(surface, surface.0 as f32 / 360.0, 360.0);
        assert_eq!(
            widget.frame(STEP).unwrap().unwrap().height,
            130.0,
            "{surface:?}"
        );
    }
}

#[test]
fn an_endless_render_is_stopped() {
    let mut widget = ready("module.exports={render(){for(;;){}}}");
    let start = Instant::now();
    let error = widget.frame(STEP).err();
    eprintln!("endless loop: {:?} {error:?}", start.elapsed());
    assert!(error.is_some());
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn unbounded_allocation_is_stopped() {
    let mut widget =
        ready("const a=[];module.exports={render(){for(;;)a.push(new Array(1000).fill(1.5))}}");
    let error = widget.frame(STEP).err();
    eprintln!("allocation: {error:?}");
    assert!(error.is_some());
}

#[test]
fn ambient_apis_are_absent() {
    for name in [
        "process",
        "fetch",
        "XMLHttpRequest",
        "WebSocket",
        "Deno",
        "Bun",
        "navigator",
        "Worker",
    ] {
        let source: &'static str = Box::leak(
            format!(
                "if(typeof {name}!=='undefined')throw new Error('present');module.exports={{render(){{return null}}}}"
            )
            .into_boxed_str(),
        );
        assert_eq!(ready(source).frame(STEP).err(), None, "{name}");
    }
    for module in ["fs", "net", "child_process", "os", "/etc/hostname", "../x"] {
        let source: &'static str =
            Box::leak(format!("require({module:?});module.exports={{}}").into_boxed_str());
        assert!(ready(source).frame(STEP).is_err(), "{module}");
    }
}

/// Work the script budgets might miss. Runaway regexes are tested in a killable subprocess.
#[test]
fn work_outside_plain_script_loops() {
    let probe = |source: &'static str| {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let error = ready(source).frame(STEP).err();
            let _ = send.send((start.elapsed(), error));
        });
        receive.recv_timeout(Duration::from_secs(3)).ok()
    };
    for (name, source) in [
        (
            "catch the watchdog",
            "module.exports={render(){for(;;){try{for(;;){}}catch(e){}}}}",
        ),
        (
            "huge string",
            "module.exports={render(){let s='x';for(;;)s+=s}}",
        ),
        (
            "20k nodes",
            "const ui=require('@rune/ui');module.exports={render(){return ui.col({},Array.from({length:20000},(_, i)=>ui.box({key:String(i),w:4,h:4})))}}",
        ),
        (
            "1 MB of text",
            "const ui=require('@rune/ui');module.exports={render(){return ui.text('word '.repeat(200000),{size:12})}}",
        ),
    ] {
        let result = probe(source);
        eprintln!("{name}: {result:?}");
        assert!(result.is_some(), "{name}");
    }
}

#[test]
fn a_replacement_gpu_process_gets_the_glyphs_again() {
    let mut widget = ready(include_str!("../fixture/ci-card.psychoscript"));
    settle(&mut widget, 30);
    let mut size = || {
        let mut scene = Vec::new();
        widget.scene(STEP, &mut scene).unwrap().unwrap();
        scene.len()
    };
    let (first, next) = (size(), size());
    assert!(next < first / 2, "{first} then {next}");
    widget.frame(STEP).unwrap().unwrap();
    let mut scene = Vec::new();
    widget.scene(STEP, &mut scene).unwrap().unwrap();
    let mut reader = scene::Reader::default();
    reader.read(&scene, (360, 240)).unwrap();
    assert!(!reader.pages.is_empty());
}

#[test]
fn drawings_that_are_wrong_or_too_costly_name_the_problem() {
    let error = |node: &str| {
        let source = format!(
            "const ui=require('@rune/ui');const zigzag=(n)=>'M'+Array.from({{length:n}},(_,i)=>(i*7919%540)+' '+(i*104729%200)).join('L');module.exports={{render(){{return {node}}}}}"
        );
        ready(Box::leak(source.into_boxed_str())).frame(STEP).err()
    };
    let draw = |item: &str| error(&format!("ui.draw({{w:540,h:200,items:[{item}]}})"));
    assert_eq!(draw("{d:'M0 0L9 9',stroke:'#ffffff'},false,null"), None);
    assert_eq!(draw("{d:zigzag(4000),stroke:'#ffffff'}"), None);
    for (item, reason) in [
        ("{d:'M0 0L9 9 oops',stroke:'#ffffff'}", "command 3"),
        ("{d:'M0 0L9 9',stroke:'red-ish'}", "isn't a color"),
        ("{d:'M0 0L9 9',colour:'#ffffff'}", "unknown `colour`"),
        ("{d:'M0 0L1e9 9',stroke:'#ffffff'}", "coordinates"),
        ("{d:zigzag(5000),stroke:'#ffffff'}", "commands"),
        ("{d:zigzag(2000),fill:'#ffffff'}", "cross themselves"),
        ("{d:zigzag(2000),stroke:'#ffffff80'}", "cross themselves"),
        ("{d:'M0 5H2200',stroke:'#ffffff',dash:[1,1]}", "dashes"),
        (
            "...Array.from({length:300},()=>({d:'M0 0L9 9'}))",
            "256 items",
        ),
    ] {
        let error = draw(item).unwrap_or_default();
        assert!(error.contains(reason), "{item}: {error}");
    }
    for (node, reason) in [
        ("ui.draw({w:9,h:9,view:[0,5],items:[]})", "`view`"),
        ("ui.chart({series:[]})", "`series`"),
        (
            "ui.chart({type:'donut',series:[{values:[1]}]})",
            "`type` is",
        ),
        (
            "ui.chart({series:[{values:new Array(400).fill(1)}]})",
            "366 values",
        ),
        ("ui.chart({type:'pie',series:[{values:[-1]}]})", "negative"),
        ("ui.mermaid({text:'x'.repeat(9000)})", "8192 bytes"),
        ("ui.mermaid({text:'nonsense'})", "mermaid:"),
    ] {
        let error = error(node).unwrap_or_default();
        assert!(error.contains(reason), "{node}: {error}");
    }
}

#[test]
fn pointing_at_a_chart_shows_its_value_without_script_code() {
    for kind in ["line", "area", "bar", "pie"] {
        let source = format!(
            "const ui=require('@rune/ui');module.exports={{render(){{return ui.chart({{type:'{kind}',labels:['a','b'],series:[{{values:[3,5]}}]}})}}}}"
        );
        let mut widget = ready(Box::leak(source.into_boxed_str()));
        settle(&mut widget, 20);
        let before = widget.bgra.clone();
        widget.pointer_move(300, 90);
        settle(&mut widget, 20);
        assert!(widget.bgra != before, "{kind}: nothing appeared");
        widget.pointer_leave();
        settle(&mut widget, 40);
        assert!(widget.bgra == before, "{kind}: something stayed");
    }
}

#[test]
fn a_timer_keeps_running_whatever_the_time_between_frames() {
    let source = "const ui=require('@rune/ui');let t=0;setInterval(()=>{t++},16);module.exports={render(){return ui.text(String(t),{size:20})}}";
    for step in [5, 8, 9, 16, 17, 20, 33] {
        let mut widget = ready(source);
        for _ in 0..60 {
            let painted = widget.frame(Duration::from_millis(step)).unwrap().unwrap();
            let next = painted.next.expect("a timer is waiting");
            assert!(next <= Duration::from_millis(17), "{step} ms: {next:?}");
        }
    }
}

#[test]
fn a_timer_set_after_a_pause_and_a_slow_one_are_on_time() {
    let source = "const ui=require('@rune/ui');let t=0;module.exports={render(){return ui.col({w:'full',h:100,role:'button',label:'x',onPress(){setInterval(()=>{t++},400)}},[ui.text(String(t),{size:20})])}}";
    let mut widget = ready(source);
    settle(&mut widget, 3);
    let pause = Duration::from_millis(300);
    std::thread::sleep(pause);
    widget.pass(pause);
    widget.pointer_down(50, 50);
    widget.pointer_up(50, 50);
    let next = |widget: &mut Widget, dt| widget.frame(dt).unwrap().unwrap().next.unwrap();
    // A press may still be animating.
    let mut left = next(&mut widget, Duration::ZERO);
    let mut waited = Duration::ZERO;
    while left < Duration::from_millis(50) {
        waited += STEP;
        left = next(&mut widget, STEP);
    }
    let off = (waited + left).abs_diff(Duration::from_millis(400));
    assert!(off < Duration::from_millis(60), "{off:?} off");
    // One wait reaches the next tick.
    let before = widget.bgra.clone();
    let left = next(&mut widget, left + Duration::from_millis(1));
    assert!(widget.bgra != before, "no tick");
    assert!(left > Duration::from_millis(300), "{left:?}");
}

/// A widget whose content is `node` above a box as tall as `n` counts, in points.
fn counting(setup: &str, node: &str) -> Widget {
    let source = format!(
        "const ui=require('@rune/ui');let n=0;{setup};module.exports={{render(){{return ui.col({{w:'full'}},[{node},ui.box({{w:'full',h:n}})])}}}}"
    );
    ready(Box::leak(source.into_boxed_str()))
}

fn height(widget: &mut Widget) -> f32 {
    // A frame reports the height of the one before.
    widget.frame(Duration::ZERO).unwrap();
    widget.frame(Duration::ZERO).unwrap().unwrap().height
}

#[test]
fn very_unequal_slices_and_translucent_colors_draw() {
    let pie = |values: &str, color: &str| {
        let node = format!(
            "ui.chart({{type:'pie',key:'p',h:160,labels:['a','b','c'],series:[{{values:{values}}}],colors:['{color}','#00ff00','#0000ff']}})"
        );
        let mut widget = counting("", &node);
        settle(&mut widget, 5);
        widget
    };
    for values in ["[1e9,1,1e9]", "[1,1e-9]", "[1e38,3e38,3e38]", "[0,0]"] {
        pie(values, "#ff0000");
    }
    let alpha = |widget: &Widget, x: usize, y: usize| widget.bgra[(y * 360 + x) * 4 + 3];
    // Pointing at another slice's row dims this one, which never makes it more solid.
    let mut widget = pie("[1,1]", "#ff000040");
    let before = alpha(&widget, 145, 80);
    widget.pointer_move(300, 91);
    settle(&mut widget, 20);
    let dimmed = alpha(&widget, 145, 80);
    assert!(0 < dimmed && dimmed < before, "{before} then {dimmed}");
    let area = |color: &str| {
        let node =
            format!("ui.chart({{type:'area',h:160,series:[{{values:[9,9,9],color:'{color}'}}]}})");
        let mut widget = counting("", &node);
        settle(&mut widget, 5);
        (60..150)
            .map(|y| u32::from(alpha(&widget, 180, y)))
            .sum::<u32>()
    };
    let (solid, faint) = (area("#ff0000"), area("#ff000040"));
    assert!(faint * 2 < solid, "{faint} against {solid}");
}

#[test]
fn a_fill_pays_for_the_edge_that_closes_it() {
    let error = |d: &str, paint: &str| {
        counting(
            "",
            &format!("ui.draw({{w:300,h:200,items:[{{d:{d},{paint}}}]}})"),
        )
        .frame(STEP)
        .err()
        .unwrap_or_default()
    };
    // Each open part is two lines; only its closing edge crosses the others.
    let open = "Array.from({length:90},(_,i)=>`M${i} 0L300 ${200+i}L${299-i} 0`).join('')";
    let teeth = "Array.from({length:80},(_,i)=>`M0 ${i}L-300 ${i}L300 ${100-i}`).join('')";
    let closed = teeth.replace("`).join", "Z`).join");
    for d in [open, teeth] {
        assert!(error(d, "fill:'#ffffff'").contains("cross"), "{d}");
    }
    assert!(error(&closed, "stroke:'#ffffff80'").contains("cross"));
    // Many separate small triangles touch nothing, not even themselves.
    let small = "Array.from({length:680},(_,i)=>`M${i%40*7} ${(i/40|0)*7}h5v5`).join('')";
    assert_eq!(error(small, "fill:'#ffffff'"), "");
    let more = small.replace("680", "690");
    assert!(error(&more, "fill:'#ffffff'").contains("2048 points"));
}

#[test]
fn dashes_are_counted_at_the_size_they_are_drawn() {
    let error = |size: &str, view: &str, d: &str| {
        let node = format!(
            "ui.draw({{{size},view:{view},items:[{{d:'{d}',stroke:'#ffffff',cap:'butt',dash:[2,2]}}]}})"
        );
        let mut widget = counting("", &node);
        (0..3)
            .find_map(|_| widget.frame(STEP).err())
            .unwrap_or_default()
    };
    // 8000 units long, but 300 points on screen.
    assert_eq!(error("w:300,h:20", "[8000,20]", "M0 10H8000"), "");
    // 30 units long, but 15,000 points on screen.
    let back = "M0 5H9H1H9H1H9";
    assert!(error("w:4000,h:20", "[10,10]", back).contains("1000 dashes"));
    // The size is only known once it is laid out.
    let many = format!("M0 5{}", "H9H1".repeat(20));
    assert!(error("w:'full',h:20", "[10,10]", &many).contains("1000 dashes"));
    // The closing edge has dashes too.
    assert!(error("w:4000,h:20", "[4000,20]", "M0 5H2200H2100Z").contains("1000 dashes"));
    // Each of these is fine alone.
    let node = "ui.draw({w:4000,h:20,items:Array.from({length:6},()=>({d:'M0 5H3600',stroke:'#ffffff',dash:[2,2]}))})";
    let error = counting("", node).frame(STEP).err().unwrap_or_default();
    assert!(error.contains("2000 dashes"), "{error}");
}

#[test]
fn pointer_handlers_on_the_added_nodes_change_the_script() {
    for (name, node) in [
        (
            "draw",
            "ui.draw({w:300,h:100,items:[{d:'M0 0H300V100H0Z',fill:'#ffffff'}],EVENTS})",
        ),
        ("mermaid", "ui.mermaid({text:'graph TD\\nA-->B',EVENTS})"),
        ("tilt", "ui.tilt({EVENTS},[ui.box({w:300,h:100})])"),
        ("line", "ui.chart({series:[{values:[3,5]}],h:100,EVENTS})"),
        (
            "area",
            "ui.chart({type:'area',series:[{values:[3,5]}],h:100,EVENTS})",
        ),
        (
            "bar",
            "ui.chart({type:'bar',series:[{values:[3,5]}],h:100,EVENTS})",
        ),
        (
            "pie",
            "ui.chart({type:'pie',series:[{values:[3,5]}],h:100,EVENTS})",
        ),
    ] {
        let events = "onPress(){n+=10},onHover(event){n+=event.entered?1:100}";
        let mut widget = counting("", &node.replace("EVENTS", events));
        let start = settle_height(&mut widget);
        let mut added = |act: fn(&mut Widget)| {
            act(&mut widget);
            settle_height(&mut widget) - start
        };
        assert_eq!(added(|widget| widget.pointer_move(40, 50)), 1.0, "{name}");
        assert_eq!(
            added(|widget| {
                widget.pointer_down(40, 50);
                widget.pointer_up(40, 50);
            }),
            11.0,
            "{name}"
        );
        assert_eq!(added(Widget::pointer_leave), 111.0, "{name}");
        if name == "pie" {
            // A row of the legend, which has a hover handler of its own.
            let pressed = settle_height(&mut widget);
            widget.pointer_down(300, 50);
            widget.pointer_up(300, 50);
            assert_eq!(settle_height(&mut widget) - pressed, 11.0);
        }
        let error = counting("", &node.replace("EVENTS", "onDrag(){}"))
            .frame(STEP)
            .err();
        assert!(
            error.is_some_and(|error| error.contains("onDrag")),
            "{name}"
        );
    }
}

/// The content's height, whether or not the CPU can paint it.
fn settle_height(widget: &mut Widget) -> f32 {
    for _ in 0..30 {
        widget.frame(STEP).unwrap();
    }
    HEIGHT.get()
}

#[test]
fn charts_with_numeric_keys_are_separate() {
    for kind in ["line", "pie"] {
        let chart = |key: &str| {
            format!("ui.chart({{type:'{kind}',key:{key},h:80,series:[{{values:[3,5]}}]}})")
        };
        let node = format!("{},{}", chart("1"), chart("2"));
        let mut widget = counting("", &node);
        let half = settle_height(&mut widget) as usize / 2 * 360 * 4;
        let before = widget.bgra.clone();
        widget.pointer_move(300, 45);
        settle(&mut widget, 20);
        assert!(
            widget.bgra[..half] != before[..half],
            "{kind}: nothing appeared"
        );
        assert!(
            widget.bgra[half..] == before[half..],
            "{kind}: both changed"
        );
        let error = counting("", &chart("[1]")).frame(STEP).err();
        assert!(error.is_some_and(|error| error.contains("key")), "{kind}");
    }
}

#[test]
fn time_out_of_sight_runs_a_timer_once() {
    for wait in [16, 400] {
        let mut widget = counting(&format!("setInterval(()=>{{n++}},{wait})"), "null");
        settle(&mut widget, 3);
        for pause in [Duration::from_secs(2), Duration::from_secs(86400)] {
            let before = height(&mut widget);
            widget.pause(pause);
            assert_eq!(height(&mut widget) - before, 1.0, "{wait} ms, {pause:?}");
        }
    }
}

#[test]
fn timers_keep_time_while_slow_frames_are_in_sight() {
    let ticks = |wait: u32, frame: u64, frames: u32| {
        let mut widget = counting(&format!("setInterval(()=>{{n++}},{wait})"), "null");
        let before = height(&mut widget);
        for _ in 0..frames {
            widget.frame(Duration::from_millis(frame)).unwrap();
        }
        height(&mut widget) - before
    };
    // Frames that never fall on a tick, for a minute.
    for (frame, frames) in [(230, 261), (2700, 23)] {
        let ticks = ticks(1000, frame, frames);
        assert!((59.0..=62.0).contains(&ticks), "{frame} ms: {ticks} ticks");
    }
    let ticks = ticks(16, 200, 10);
    assert!((118.0..=126.0).contains(&ticks), "{ticks} ticks in 2 s");
}

#[test]
fn one_very_late_frame_in_sight_keeps_the_clock_right() {
    let mut widget = ready(
        "const ui=require('@rune/ui');let n=0;setInterval(()=>{n=performance.now()},1000);
        module.exports={render(){return ui.col({w:'full'},[ui.box({w:40,h:n/1000})])}}",
    );
    let before = height(&mut widget);
    widget.frame(Duration::from_secs(60)).unwrap();
    // However few ticks fit, the next one reads the right time.
    widget.frame(Duration::from_millis(1100)).unwrap();
    let passed = height(&mut widget) - before;
    assert!((59.0..=61.2).contains(&passed), "{passed} s");
}

#[test]
fn a_script_slower_than_its_timer_skips_ticks_but_not_time() {
    // Each render takes longer than the timer waits, and than a frame spends on late timers.
    let slow = "ui.box({h:(()=>{const end=Date.now()+20;while(Date.now()<end){}return s*100})()})";
    let setup = "let s=0;setInterval(()=>{s++},16);setInterval(()=>{n++},1000)";
    let mut widget = counting(setup, slow);
    settle(&mut widget, 2);
    // Ticks of the fast timer and of the one that counts seconds.
    let counts = |widget: &mut Widget| {
        let height = height(widget);
        ((height / 100.0).floor(), height % 100.0)
    };
    // Returns the seconds counted so far.
    let late = |widget: &mut Widget, dt| {
        let before = counts(widget);
        widget.frame(dt).unwrap();
        let after = counts(widget);
        // One tick when it was due, and one for all that were late, instead of 25 or more.
        assert!(
            (1.0..=3.0).contains(&(after.0 - before.0)),
            "{before:?} {after:?}"
        );
        after.1
    };
    let (start, clock) = (counts(&mut widget).1, CLOCK.get());
    let mut seconds = 0.0;
    for _ in 0..15 {
        seconds = late(&mut widget, Duration::from_millis(400)) - start;
    }
    assert!((CLOCK.get() - clock - 6.0).abs() < 0.001);
    assert!((5.0..=6.0).contains(&seconds), "{seconds}");
    late(&mut widget, Duration::from_secs(1800));
    assert!((CLOCK.get() - clock - 1806.0).abs() < 0.001);
}

#[test]
fn a_pause_between_two_visible_times_adds_one_tick() {
    let mut widget = counting("setInterval(()=>{n++},1000)", "null");
    widget.pass(Duration::from_millis(900));
    widget.pause(Duration::from_secs(5));
    widget.pass(Duration::from_millis(200));
    assert_eq!(height(&mut widget), 1.0);
}

#[test]
fn a_countdown_from_the_widgets_clock_is_right_even_when_ticks_are_skipped() {
    let slow = "ui.box({h:(()=>{const end=Date.now()+20;while(Date.now()<end){}return 0})()})";
    // `n` is the seconds left of 60.
    let setup = "const end=performance.now()+60000;let s=0;setInterval(()=>{s++},16);\
        setInterval(()=>{n=Math.ceil((end-performance.now())/1000)},100)";
    let mut widget = counting(setup, slow);
    for _ in 0..25 {
        widget.frame(Duration::from_millis(400)).unwrap();
    }
    let left = height(&mut widget);
    assert!((50.0..=51.0).contains(&left), "{left}");
    // Out of sight, the clock stops with the timers.
    widget.pause(Duration::from_secs(3600));
    let left = height(&mut widget);
    assert!((49.0..=51.0).contains(&left), "{left}");
}

#[test]
fn a_one_shot_timer_fires_once_and_on_time_in_sight() {
    let mut widget = counting("setTimeout(()=>{n++},1000)", "null");
    for (frame, fired) in [(700, 0.0), (290, 0.0), (20, 1.0), (5000, 1.0)] {
        widget.frame(Duration::from_millis(frame)).unwrap();
        assert_eq!(height(&mut widget), fired, "after {frame} ms more");
    }
}

/// Bkpr's Catppuccin Latte and Mocha, roughly.
const LIGHT: &str =
    "eff1f5e6e9ef4c4f696c6f85bcc0ccdce0e8ccd0da1e66f540a02bdf8e1dd20f398839ef179299";
const MOCHA: &str =
    "1e1e2e181825cdd6f4a6adc845475a313244585b7089b4faa6e3a1f9e2aff38ba8cba6f794e2d5";

fn pixel(widget: &Widget, x: u32, y: u32) -> [u8; 4] {
    let mut out = Vec::new();
    widget.copy_rgba([x, y, x + 1, y + 1], &mut out);
    out.try_into().unwrap()
}

fn restyle(widget: &mut Widget, colors: &str) {
    widget.set_theme(theme::Theme::parse(colors).unwrap());
    // Boxes that react to the pointer fade to their new color.
    settle(widget, 60);
}

#[test]
fn a_new_theme_recolors_a_running_widget_and_keeps_its_state_and_own_colors() {
    let mut widget = ready(
        "const ui=require('@rune/ui');let n=0;module.exports={render(){return ui.col({w:'full'},[
            ui.box({w:40,h:40,fill:'card',onPress(){n+=50}}),
            ui.box({w:40,h:40,fill:ui.hex('#ff0000')}),
            ui.draw({w:40,h:40,items:[{d:'M0 0H40V40H0Z',fill:'accent'}]}),
            ui.text('MMMM',{size:30,weight:'bold',w:'full'}),
            ui.box({w:40,h:n})])}}",
    );
    restyle(&mut widget, LIGHT);
    let ink = |widget: &Widget| {
        // The most solid pixel of the letters.
        let mut pixels = Vec::new();
        widget.copy_rgba([0, 122, 100, 155], &mut pixels);
        let pixels = pixels.as_chunks::<4>().0.iter().copied();
        pixels.max_by_key(|pixel| pixel[3]).unwrap()
    };
    let look = |widget: &Widget| {
        let [card, own, accent] = [20, 60, 100].map(|y| pixel(widget, 20, y));
        (card, own, accent, ink(widget))
    };
    let red = [255, 0, 0, 255];
    let light = (
        [0xe6, 0xe9, 0xef, 255],
        red,
        [0x1e, 0x66, 0xf5, 255],
        [0x4c, 0x4f, 0x69, 255],
    );
    assert_eq!(look(&widget), light);
    widget.pointer_down(20, 20);
    widget.pointer_up(20, 20);
    let before = height(&mut widget);
    restyle(&mut widget, MOCHA);
    let dark = (
        [0x18, 0x18, 0x25, 255],
        red,
        [0x89, 0xb4, 0xfa, 255],
        [0xcd, 0xd6, 0xf4, 255],
    );
    assert_eq!(look(&widget), dark);
    assert_eq!(height(&mut widget), before);
    assert!(before > 170.0, "the press counted: {before}");
    restyle(&mut widget, LIGHT);
    assert_eq!(look(&widget), light);
}

#[test]
fn charts_and_diagrams_follow_the_theme_except_for_their_own_colors() {
    let chart = |kind: &str, color: &str| {
        format!("ui.chart({{type:'{kind}',h:200,labels:['a'],series:[{{values:[1]{color}}}]}})")
    };
    let mermaid = "ui.mermaid({text:'flowchart LR\\n A[One] --> B[Two]'})".to_owned();
    for (node, inherits) in [
        (chart("bar", ""), "1e66f5"),
        (chart("line", ""), "4c4f69"),
        (chart("pie", ""), "1e66f5"),
        (chart("bar", ",color:'success'"), "40a02b"),
        (chart("bar", ",color:'#ff0000'"), "ff0000"),
        (mermaid, "e6e9ef"),
    ] {
        let mut widget = ready(Box::leak(
            format!("const ui=require('@rune/ui');module.exports={{render(){{return ui.col({{w:'full'}},[{node}])}}}}")
                .into_boxed_str(),
        ));
        restyle(&mut widget, LIGHT);
        let mut pixels = Vec::new();
        widget.copy_rgba([0, 0, 360, 240], &mut pixels);
        let wanted = u32::from_str_radix(inherits, 16).unwrap().to_be_bytes();
        let near = |pixel: &&[u8; 4]| {
            pixel[3] > 100 && (0..3).all(|part| pixel[part].abs_diff(wanted[part + 1]) <= 40)
        };
        let count = pixels.as_chunks::<4>().0.iter().filter(near).count();
        assert!(count > 15, "{node}: {count} pixels like {inherits}");
    }
}

#[test]
fn the_guide_example_runs_and_reacts() {
    let guide = include_str!("../../../integration/widgets/guide.md");
    let code = guide.split("```js\n").nth(1).unwrap();
    let mut widget = ready(code.split("```").next().unwrap());
    let before = settle(&mut widget, 5).pop().unwrap();
    assert_eq!(widget.error(), None);
    assert!(before.dirty.is_empty());
    assert!(before.height < 300.0, "{}", before.height);
    widget.pointer_down(330, 26);
    widget.pointer_up(330, 26);
    let after = settle(&mut widget, 5);
    assert!(after.iter().any(|painted| !painted.dirty.is_empty()));
    assert_eq!(widget.error(), None);
    // Everything it names exists.
    for name in theme::NAMES {
        assert!(guide.contains(&format!("`{name}`")), "{name}");
    }
}

#[test]
fn every_text_prop_in_the_guide_changes_the_text() {
    let guide = include_str!("../../../integration/widgets/guide.md");
    let props = guide.split("`ui.text(words, { ").nth(1).unwrap();
    let props = props.split(" }").next().unwrap();
    let draw = |props: &str| {
        let source = format!(
            "const ui=require('@rune/ui');module.exports={{render(){{return ui.col({{w:'full'}},[ui.text('Text 1111',{{{props}}})])}}}}"
        );
        let mut widget = Widget::new(&source);
        widget.resize((360, 240), 1.0, 360.0);
        settle(&mut widget, 3);
        assert_eq!(widget.error(), None, "{props}");
        let mut pixels = Vec::new();
        widget.copy_rgba([0, 0, 360, 240], &mut pixels);
        pixels
    };
    let plain = draw("");
    for prop in props.split(", ") {
        let value = match prop {
            "size" => "20",
            "weight" => "'semibold'",
            "color" => "'accent'",
            "tabular" => "true",
            "textAlign" => "'end'",
            other => panic!("no example for `{other}`"),
        };
        assert!(draw(&format!("{prop}:{value}")) != plain, "{prop}");
    }
}

#[test]
fn a_diagram_fits_the_chat_it_is_in_unless_told_otherwise() {
    let widget = |width: &str| {
        let source = format!(
            "const ui=require('@rune/ui');module.exports={{render(){{return ui.col({{w:'full',pad:12}},[ui.mermaid({{text:'sequenceDiagram\\n Alice->>Bob: hello there\\n Bob->>Carol: a long message goes here\\n Carol->>Dave: another long message\\n Dave->>Eve: ok'{width}}})])}}}}"
        );
        Widget::new(&source)
    };
    let height = |widget: &mut Widget, chat: u32| {
        widget.resize((chat, 400), 1.0, chat as f32);
        settle(widget, 3).pop().unwrap().height
    };
    let mut automatic = widget("");
    let narrow = height(&mut automatic, 400);
    assert_eq!(narrow, height(&mut widget(",maxW:376"), 400));
    // The same widget follows its chat.
    let wide = height(&mut automatic, 650);
    assert_eq!(wide, height(&mut widget(",maxW:626"), 650));
    assert!(narrow < wide);
}

#[test]
fn a_script_may_log_an_error_it_handled() {
    let guide = include_str!("../../../integration/widgets/guide.md");
    assert!(guide.contains("`console.debug`, `log`, `info`, `warn` and `error` do nothing"));
    let mut widget = ready(
        "module.exports={render(){for(const name of ['debug','log','info','warn','error'])console[name](new Error('x'));return null}}",
    );
    settle(&mut widget, 3);
    assert_eq!(widget.error(), None);
    assert!(
        ready("module.exports={render(){throw new Error('x')}}")
            .frame(STEP)
            .is_err()
    );
}

#[test]
fn chart_colors_stay_apart_when_the_terminal_reports_only_text_and_background() {
    // What the client sends then: every accent is the text's color.
    for (bg, text) in [("101418", "d8dee9"), ("ffffff", "1f2328")] {
        let colors: String = theme::NAMES
            .iter()
            .map(|name| {
                if ["bg", "card", "hover", "press"].contains(name) {
                    bg
                } else {
                    text
                }
            })
            .collect();
        let mut widget = ready(
            "const ui=require('@rune/ui');module.exports={render(){return ui.col({w:'full'},[
                ui.chart({type:'pie',h:200,labels:[],series:[{values:[1,1,1,1,1,1,1]}]})])}}",
        );
        restyle(&mut widget, &colors);
        let mut pixels = Vec::new();
        widget.copy_rgba([0, 0, 360, 200], &mut pixels);
        let mut counts = std::collections::HashMap::new();
        for pixel in pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] == 255)
        {
            *counts.entry(*pixel).or_insert(0) += 1;
        }
        let mut areas: Vec<_> = counts
            .into_iter()
            .filter(|(_, count)| *count > 600)
            .collect();
        areas.sort_unstable();
        let areas: Vec<_> = areas.into_iter().map(|(color, _)| color).collect();
        assert!(areas.len() >= 7, "{areas:?}");
        for (index, a) in areas.iter().enumerate() {
            for b in &areas[index + 1..] {
                let apart = (0..3)
                    .map(|part| u32::from(a[part].abs_diff(b[part])))
                    .sum::<u32>();
                assert!(apart > 40, "{a:?} and {b:?}");
            }
        }
    }
}
