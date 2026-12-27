use super::*;
use crate::{host_wire, process::*};
use anyhow::bail;
use std::{path::Path, process::Command};

const BUDGET: PixelBudget = PixelBudget {
    cpu: 400 << 20,
    gpu: 1200 << 20,
};
/// 40 by 19 cells of a terminal.
const AREA: Area = Area {
    width: 400,
    limit: (400, 380),
    cell: (10, 20),
    base: 20.0 / 18.0,
    measure: 19.0 * 18.0,
    enlarge: false,
};
/// The surface of the 90 points that the fixtures are high.
const TARGET: InputTarget = (1, (400, 100));

/// Passes on the size of each new surface and a copy of its pixels.
#[derive(Default)]
struct Whole(Option<Surface>, Vec<[u32; 4]>);

struct Shown {
    surface: Option<Surface>,
    rects: Vec<[u32; 4]>,
    pixels: Vec<u8>,
}

impl Encoder for Whole {
    type Output = Shown;

    fn resize(&mut self, _area: Area, surface: Surface) -> Result<()> {
        self.0 = Some(surface);
        Ok(())
    }

    fn changed(&mut self, rect: [u32; 4]) {
        self.1.push(rect);
    }

    fn encode(&mut self, pixels: &[u8]) -> Result<Option<Encoded<Shown>>> {
        Ok(Some(Encoded {
            output: Shown {
                surface: self.0.take(),
                rects: std::mem::take(&mut self.1),
                pixels: pixels.to_vec(),
            },
            bytes: pixels.len(),
        }))
    }
}

fn show(widget: &Worker<Shown>, visible: bool) {
    widget.present(Presentation {
        area: Some((1, AREA)),
        visible,
        sharing: 1,
        colors: None,
    });
}

fn next(widget: &mut Worker<Shown>) -> Result<Shown> {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(ready) = widget.take(|_| false) {
            return ready.map(|update| update.output);
        }
        assert!(Instant::now() < end);
        let mut wake = libc::pollfd {
            fd: widget.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized descriptor owned by `widget`.
        unsafe { libc::poll(&mut wake, 1, 1000) };
    }
}

fn first_picture(widget: &mut Worker<Shown>) -> Result<Surface> {
    Ok(next(widget)?.surface.expect("a new surface"))
}

fn finished(script: Script) -> Result<Surface> {
    let prepare = move |_: &CancellationToken| Ok(script);
    let mut widget = Worker::start(limits(), Whole::default(), prepare).unwrap();
    show(&widget, true);
    first_picture(&mut widget)
}

/// Answers every frame request with "at rest, 90 points high, nothing changed".
const STILL: &str = r"while read -r line; do case $line in f*)
    printf '\0\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done";

/// Can't draw anything on the CPU. Its scenes are empty and 90 points high.
const GPU_ONLY: &str = r"while read -r line; do case $line in f*) printf '\3';;
    v*) printf '\2\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done";

#[test]
fn replies_are_read_within_the_hosts_limits() {
    assert_eq!(MAX_RECTS as usize, host_wire::MAX_RECTS);
    assert_eq!(MAX_SCENE, host_wire::MAX_SCENE);
    const { assert!(MAX_ERROR_BYTES >= host_wire::MAX_ERROR) };
}

#[test]
fn a_changed_rectangle_lands_in_its_place_on_an_empty_surface() {
    // A 2x1 rectangle at (3, 1), after "at rest, 90 points high, one change".
    let mut widget = Worker::start(limits(), Whole::default(), |_| {
        Ok(script(
            r"while read -r line; do case $line in f*)
                printf '\0\377\377\377\377\220\137\1\0\1\0\0\0'
                printf '\3\0\0\0\1\0\0\0\5\0\0\0\2\0\0\0AAAABBBB';; esac; done",
            None,
        ))
    })
    .unwrap();
    show(&widget, true);
    let shown = next(&mut widget).unwrap();
    assert_eq!(shown.surface.unwrap().pixels, (400, 100));
    assert_eq!(shown.rects, [[3, 1, 5, 2]]);
    assert_eq!(shown.pixels.len(), 400 * 100 * 4);
    let start = (400 + 3) * 4;
    assert_eq!(&shown.pixels[start..start + 8], b"AAAABBBB");
    assert!(shown.pixels[..start].iter().all(|&byte| byte == 0));
    assert!(shown.pixels[start + 8..].iter().all(|&byte| byte == 0));
}

#[test]
fn a_held_update_waits_and_a_failure_doesnt() {
    let mut widget = Worker::start(limits(), Whole::default(), |_| bail!("broken")).unwrap();
    let error = next(&mut widget).err().unwrap();
    assert_eq!(error.to_string(), "broken");
    let output = Shown {
        surface: None,
        rects: Vec::new(),
        pixels: Vec::new(),
    };
    widget.shared.0.lock().unwrap().ready = Some(Ok(Update {
        revision: 7,
        output,
    }));
    assert!(widget.take(|update| update.revision == 7).is_none());
    let taken = widget.take(|update| update.revision != 7).unwrap();
    assert_eq!(taken.unwrap().revision, 7);
}

fn shell(script: &str) -> Program {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", script, "widget-fixture"])
        .arg(std::env::var_os("PATH").unwrap_or_default());
    Program::unchecked(command)
}

fn script(host: &str, gpu: Option<&str>) -> Script {
    Script {
        source: "x\n".into(),
        host: shell(host),
        gpu: gpu.map(shell),
    }
}

fn recording_host(log: &Path, kinds: &str) -> Script {
    let mut fixture = script(
        r#"while read -r line; do case $line in [$3]*) printf '%s\n' "$line" >> "$2";; esac
            case $line in f*) printf '\0\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done"#,
        None,
    );
    fixture.host.arg(log);
    fixture.host.arg(kinds);
    fixture
}

fn limits() -> &'static Limits {
    Box::leak(Box::new(Limits::new(1, 1, BUDGET)))
}

fn host<'a>(script: &str, cancel: &'a UnixStream) -> Host<'a> {
    Host::start(
        &mut shell(script),
        limits().running.try_acquire().ok(),
        cancel,
    )
    .unwrap()
}

#[test]
fn a_host_that_ignores_its_input_ends_at_the_deadline_or_when_dropped() {
    let (wake, cancel) = UnixStream::pair().unwrap();
    // More than a pipe holds, so the write has to wait.
    let bytes = vec![b'x'; 2 * PIPE_BYTES];
    let mut stalled = host("kill -STOP $$", &cancel);
    let error = stalled.write(&bytes, Instant::now() + Duration::from_millis(50));
    assert_eq!(error.unwrap_err().to_string(), "it took too long to draw");
    let far = Instant::now() + Duration::from_secs(60);
    std::thread::scope(|scope| {
        let write = scope.spawn(|| {
            let mut stalled = host("kill -STOP $$", &cancel);
            let write = stalled.write(&bytes, far).unwrap_err();
            let read = stalled.read(&mut [0], far).unwrap_err();
            let id = stalled.child.id();
            drop(stalled);
            (write.to_string(), read.to_string(), id)
        });
        drop(wake);
        let (write, read, id) = write.join().unwrap();
        assert_eq!([write, read], ["it was stopped", "it was stopped"]);
        assert!(!Path::new(&format!("/proc/{id}")).exists(), "not reaped");
    });
}

#[test]
fn the_next_host_starts_only_after_the_previous_one_is_reaped() {
    let limits = limits();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("pid");
    let mut script = script(r#"echo $$ > "$2"; kill -STOP $$"#, None);
    script.host.arg(&file);
    let prepare = move |_: &CancellationToken| Ok(script);
    let first = Worker::start(limits, Whole::default(), prepare).unwrap();
    show(&first, true);
    let end = Instant::now() + Duration::from_secs(2);
    let first_id = loop {
        assert!(Instant::now() < end);
        match std::fs::read_to_string(&file) {
            Ok(id) if id.ends_with('\n') => break id,
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    // Widgets stopped while they wait never prepare anything.
    for _ in 0..20 {
        let stopped = |_: &CancellationToken| panic!("admitted after Stop");
        drop(Worker::start(limits, Whole::default(), stopped).unwrap());
    }
    let (send, receive) = std::sync::mpsc::channel();
    let _second = Worker::start(limits, Whole::default(), move |_| {
        let alive = Path::new(&format!("/proc/{}", first_id.trim())).exists();
        send.send(alive).unwrap();
        bail!("enough")
    })
    .unwrap();
    assert!(receive.recv_timeout(Duration::from_millis(100)).is_err());
    drop(first);
    assert!(!receive.recv_timeout(Duration::from_secs(5)).unwrap());
}

#[test]
fn a_widgets_clock_starts_with_its_process_and_counts_a_whole_pause() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("requests");
    let script = recording_host(&log, "ptf");
    let mut widget = Worker::start(limits(), Whole::default(), move |_| Ok(script)).unwrap();
    let pause = Duration::from_millis(300);
    // Nothing runs until the widget is in sight.
    std::thread::sleep(pause);
    show(&widget, true);
    first_picture(&mut widget).unwrap();
    let read = || std::fs::read_to_string(&log).unwrap();
    assert_eq!(read().lines().next(), Some("f 0"));
    std::thread::sleep(pause);
    let before = read().lines().count();
    assert!(widget.send(TARGET, Input::Move(1, 1)));
    let end = Instant::now() + Duration::from_secs(10);
    while read().lines().count() < before + 2 {
        assert!(Instant::now() < end, "{}", read());
        std::thread::sleep(Duration::from_millis(5));
    }
    let requests = read();
    let mut later = requests.lines().skip(before);
    let passed = later.next().and_then(|line| line.strip_prefix("t "));
    let passed: u128 = passed.expect("time passes first").parse().unwrap();
    assert!(passed >= pause.as_micros(), "{passed}");
    assert_eq!(later.next(), Some("f 0"));
    // Out of sight, time is told apart from the rest.
    let before = read().lines().count();
    show(&widget, false);
    std::thread::sleep(pause);
    show(&widget, true);
    assert!(widget.send(TARGET, Input::Move(2, 2)));
    while read().lines().count() < before + 4 {
        assert!(Instant::now() < end, "{}", read());
        std::thread::sleep(Duration::from_millis(5));
    }
    let requests = read();
    let mut later = requests.lines().skip(before);
    assert!(later.next().is_some_and(|line| line.starts_with("t ")));
    let away = later.next().and_then(|line| line.strip_prefix("p "));
    let away: u128 = away.expect("then the pause").parse().unwrap();
    assert!(away >= pause.as_micros(), "{away}");
    assert!(later.next().is_some_and(|line| line.starts_with("t ")));
}

#[test]
fn time_is_told_in_the_order_it_passed() {
    let start = Instant::now();
    let at = |millis| start + Duration::from_millis(millis);
    let time = |before, hidden, since| Untold {
        before: Duration::from_millis(before),
        hidden: Duration::from_millis(hidden),
        since: Duration::from_millis(since),
    };
    let mut shared = Shared::<()>::default();
    // Nothing counts before the script runs.
    shared.show(true, at(0));
    assert_eq!(shared.take_time(at(50)), time(0, 0, 0));
    shared.counted = Some(at(100));
    // Hidden and shown again within one turn, once and twice.
    shared.show(false, at(1000));
    shared.show(true, at(6000));
    assert_eq!(shared.take_time(at(6200)), time(900, 5000, 200));
    shared.show(false, at(6300));
    shared.show(true, at(6400));
    shared.show(false, at(6600));
    shared.show(true, at(7000));
    assert_eq!(shared.take_time(at(7050)), time(300, 500, 50));
    // Drawing again without a change doesn't start anything over.
    shared.show(true, at(7060));
    assert_eq!(shared.take_time(at(7100)), time(0, 0, 50));
}

#[test]
fn a_widget_hidden_while_others_draw_waits_until_it_is_back() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("requests");
    let script = recording_host(&log, "ptmf");
    let limits = limits();
    let mut widget = Worker::start(limits, Whole::default(), move |_| Ok(script)).unwrap();
    show(&widget, true);
    first_picture(&mut widget).unwrap();
    let read = || std::fs::read_to_string(&log).unwrap();
    // Another widget draws, and this one wants to.
    let busy = futures::executor::block_on(limits.drawing.acquire()).unwrap();
    let before = read().lines().count();
    assert!(widget.send(TARGET, Input::Move(1, 1)));
    std::thread::sleep(Duration::from_millis(50));
    show(&widget, false);
    let hidden = Instant::now();
    drop(busy);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(read().lines().count(), before, "{}", read());
    let away = hidden.elapsed();
    show(&widget, true);
    let end = Instant::now() + Duration::from_secs(10);
    while read().lines().count() < before + 5 {
        assert!(Instant::now() < end, "{}", read());
        std::thread::sleep(Duration::from_millis(5));
    }
    let requests = read();
    let later: Vec<_> = requests.lines().skip(before).take(5).collect();
    let [seen, paused, since, input, "f 0"] = later[..] else {
        panic!("{later:?}")
    };
    let micros = |line: &str, kind| -> u128 {
        let time = line.strip_prefix(kind).expect("in order");
        time.parse().unwrap()
    };
    assert!(micros(seen, "t ") >= 50_000, "{seen}");
    assert!(micros(paused, "p ") >= away.as_micros(), "{paused}");
    micros(since, "t ");
    assert_eq!(input, "m 1 1");
}

#[test]
fn an_unanswered_gpu_start_exits_without_another_frame() {
    let (_wake, cancel) = UnixStream::pair().unwrap();
    let mut gpu = Gpu::new(Some(shell("kill -STOP $$")));
    gpu.start(&cancel, Instant::now() + Duration::from_millis(50));
    let GpuState::Starting { ready, .. } = &gpu.state else {
        panic!("GPU did not start");
    };
    // The failure is published only after the stopped child has been reaped.
    assert!(
        ready
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        ready.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(!gpu.finish(false));
    assert!(matches!(gpu.state, GpuState::Off));
}

#[test]
fn a_widget_the_cpu_cannot_draw_moves_to_the_gpu_or_says_why_not() {
    let directory = tempfile::tempdir().unwrap();
    // Crashes the first time. Then it answers each scene, whose 16-byte request has no
    // line end, with "nothing changed".
    let gpu = r#"PATH=$1; [ -e "$2" ] || { : > "$2"; exit 1; }; printf '\0';
            while [ $(dd bs=1 count=16 2>/dev/null | wc -c) -eq 16 ]; do
                printf '\0\0\0\0\0'; done"#;
    let mut fixture = script(GPU_ONLY, Some(gpu));
    let program = fixture.gpu.as_mut().unwrap();
    program.arg(directory.path().join("crashed"));
    let drawn = finished(fixture);
    assert_eq!(drawn.unwrap().pixels, (400, 100), "90 points");
    for (gpu, why) in [
        (None, "it needs a GPU: none is set up"),
        (Some("exit 1"), "it needs a GPU: no usable graphics driver"),
        (
            // Refuses the first scene with an 8-byte text.
            Some(r"printf '\0\1\10\0\0\0too much'; kill -STOP $$"),
            "it needs a GPU: too much",
        ),
    ] {
        let error = finished(script(GPU_ONLY, gpu)).unwrap_err();
        assert_eq!(error.to_string(), why);
    }
}

#[test]
fn a_host_resize_never_retargets_queued_pointer_events() {
    let old = (1, (20, 20));
    let current = (2, (20, 20));
    let mut request = String::new();
    let mut pointer = HostPointer::default();
    pointer.deliver(old, [(old, Input::Down(3, 4))], &mut request);
    pointer.cancel(&mut request);
    pointer.deliver(
        current,
        [
            (old, Input::Up(3, 4)),
            (old, Input::Down(5, 6)),
            (old, Input::Up(5, 6)),
            (current, Input::Down(7, 8)),
            (current, Input::Up(7, 8)),
        ],
        &mut request,
    );
    assert_eq!(
        request,
        format!("d 3 4\nu {} {}\nl\nd 7 8\nu 7 8\n", OUTSIDE.0, OUTSIDE.1)
    );
}

#[test]
fn a_frame_larger_than_its_surface_is_refused() {
    let (_wake, cancel) = UnixStream::pair().unwrap();
    // Two full 2x1 rectangles: 16 bytes for an 8-byte surface.
    let rect = r"\0\0\0\0\0\0\0\0\2\0\0\0\1\0\0\0AAAABBBB";
    let mut host = host(
        &format!(r"printf '\2\0\0\0{rect}{rect}'; kill -STOP $$"),
        &cancel,
    );
    let mut picture = Picture::default();
    let far = Instant::now() + Duration::from_secs(5);
    let error = rectangles(&mut host, (2, 1), &mut picture, far)
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "malformed widget reply");
    assert_eq!(picture.pixels, b"AAAABBBB", "the first rectangle was valid");
}

#[test]
fn the_first_size_is_the_callers_guess_and_the_next_one_is_measured() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("requests");
    let script = recording_host(&log, "s");
    let mut widget = Worker::start(limits(), Whole::default(), move |_| Ok(script)).unwrap();
    // As for a terminal with 160 pixel high cells, whose scale is at its limit.
    let area = Area {
        width: 1280,
        limit: (1280, 3040),
        cell: (80, 160),
        base: 8.0,
        measure: 100.0,
        enlarge: false,
    };
    widget.present(Presentation {
        area: Some((1, area)),
        visible: true,
        sharing: 1,
        colors: None,
    });
    first_picture(&mut widget).unwrap();
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "s 1280 800 8000000 160000000\ns 1280 720 8000000 160000000\n"
    );
}

#[test]
fn an_area_it_comes_back_to_starts_a_new_surface() {
    let mut widget =
        Worker::start(limits(), Whole::default(), |_| Ok(script(STILL, None))).unwrap();
    show(&widget, true);
    first_picture(&mut widget).unwrap();
    let narrow = Area { width: 300, ..AREA };
    for (revision, area) in [(2, narrow), (3, AREA)] {
        widget.present(Presentation {
            area: Some((revision, area)),
            visible: true,
            sharing: 1,
            colors: None,
        });
    }
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < end);
        if let Some(update) = widget.take(|_| false) {
            let Update { revision, output } = update.unwrap();
            if revision == 3 {
                assert_eq!(output.surface.unwrap().pixels, (400, 100));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_new_theme_is_sent_once_and_the_current_one_before_the_first_frame() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("requests");
    let script = recording_host(&log, "cf");
    let widget = Worker::start(limits(), Whole::default(), move |_| Ok(script)).unwrap();
    let read = || std::fs::read_to_string(&log).unwrap_or_default();
    let themes = || read().lines().filter(|line| line.starts_with("c ")).count();
    let end = Instant::now() + Duration::from_secs(10);
    let show = |colors: Option<&str>, count: usize| {
        for _ in 0..3 {
            widget.present(Presentation {
                area: Some((1, AREA)),
                visible: true,
                sharing: 1,
                // Equal, but not the same allocation.
                colors: colors.map(Arc::from).as_ref(),
            });
        }
        while themes() < count {
            assert!(Instant::now() < end, "{}", read());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    show(Some("first"), 1);
    assert!(read().starts_with("c first\nf "), "{}", read());
    show(Some("second"), 2);
    // Colors that aren't known any more change nothing.
    show(None, 2);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(themes(), 2, "{}", read());
    assert!(read().contains("c second\n"));
}
