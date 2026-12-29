//! The boundary around the host process, checked from outside it.
#![cfg(target_os = "linux")]
use bkpr_widget_host::sandbox;
use rustix::process::{
    DumpableBehavior, Resource, Signal, dumpable_behavior, getpid, getrlimit,
    parent_process_death_signal, test_kill_process,
};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsFd, IntoRawFd},
        unix::process::ExitStatusExt,
    },
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

const CARD: &str = include_str!("../fixture/ci-card.psychoscript");

struct Host(Child, ChildStdin, ChildStdout);

/// `BKPR_WIDGET_BIN` tests the programs of an installed package instead of this build's.
fn installed(name: &str, built: &str) -> String {
    std::env::var("BKPR_WIDGET_BIN").map_or(built.into(), |folder| format!("{folder}/{name}"))
}

fn host_program() -> String {
    installed("bkpr-widget-host", env!("CARGO_BIN_EXE_bkpr-widget-host"))
}

fn gpu_program() -> String {
    installed("bkpr-widget-gpu", env!("CARGO_BIN_EXE_bkpr-widget-gpu"))
}

impl Host {
    fn spawn(program: &str) -> Self {
        let mut child = Command::new(program)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        Self(child, input, output)
    }

    fn start(source: &str) -> Self {
        Self::ask(source, "f 33000")
    }

    fn ask(source: &str, frame: &str) -> Self {
        let mut host = Self::spawn(&host_program());
        write!(
            host.1,
            "w {}\n{source}s 720 336 1500000 480000000\n{frame}\n",
            source.len()
        )
        .unwrap();
        host
    }

    fn scene(&mut self, width: u32, height: u32, whole: u32, scene: &[u8]) {
        let header = [width, height, whole, scene.len() as u32].map(u32::to_le_bytes);
        self.1.write_all(header.as_flattened()).unwrap();
        self.1.write_all(scene).unwrap();
    }

    fn bytes(&mut self, count: usize) -> Vec<u8> {
        let mut bytes = vec![0; count];
        self.2.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn number(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }

    fn status(&mut self) -> Option<u8> {
        let mut status = [0];
        self.2.read_exact(&mut status).ok().map(|()| status[0])
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_card_draws_inside_the_sandbox() {
    let mut host = Host::start(CARD);
    assert_eq!(host.status(), Some(0));
    let proc = format!("/proc/{}", host.0.id());
    let status = std::fs::read_to_string(format!("{proc}/status")).unwrap();
    let field = |name: &str| {
        let line = status.lines().find(|line| line.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().to_owned()
    };
    eprintln!("peak address space {} kB", field("VmPeak:"));
    assert_eq!(
        (field("Seccomp:"), field("NoNewPrivs:")),
        ("2".into(), "1".into())
    );
    assert_eq!(field("Threads:"), "1");
}

#[test]
fn fonts_and_errors_that_look_for_system_files_still_answer() {
    let text = "const ui=require('@rune/ui');module.exports={render(){return ui.col({},[
        ui.text('\u{2713} \u{1F600} \u{754C}',{size:14}),ui.text('mono',{size:14,mono:true})])}}";
    assert_eq!(Host::start(text).status(), Some(0));
    let mut failing = Host::start("require('fs');module.exports={}");
    assert_eq!(failing.status(), Some(1));
}

#[test]
fn a_wait_of_an_hour_ends_on_time() {
    let source = "const ui=require('@rune/ui');let h=50;setTimeout(()=>{h=70},3600000);module.exports={render(){return ui.box({w:'full',h})}}";
    let mut host = Host::ask(source, "f 0");
    // What it waits for next in microseconds, and its height in 1/1000 points.
    let mut frame = |request: &str| {
        host.1.write_all(request.as_bytes()).unwrap();
        assert_eq!(host.status(), Some(0));
        let (next, height) = (host.number(), host.number());
        for _ in 0..host.number() {
            let [x0, y0, x1, y1] = [0; 4].map(|_| host.number());
            host.bytes(((x1 - x0) * (y1 - y0) * 4) as usize);
        }
        (next, height)
    };
    frame("");
    let (next, height) = frame("f 0\n");
    assert_eq!(height, 50_000);
    assert!((3_599_000_000..3_601_000_000).contains(&next), "{next}");
    frame(&format!("f {next}\n"));
    assert_eq!(frame("f 0\n"), (u32::MAX, 70_000));
}

/// The old surface goes before the new one is made, or the largest would nearly fill the limit.
#[test]
fn resizing_the_largest_surface_keeps_only_one() {
    let source = "module.exports={render(){return null}}";
    let mut host = Host::spawn(&host_program());
    write!(host.1, "w {}\n{source}", source.len()).unwrap();
    for height in [4096, 4095] {
        write!(host.1, "s 4096 {height} 1000000 4096000000\nf 0\n").unwrap();
        assert_eq!(host.status(), Some(0));
        host.bytes(8);
        for _ in 0..host.number() {
            let [x0, y0, x1, y1] = [(); 4].map(|()| host.number());
            host.bytes(((x1 - x0) * (y1 - y0) * 4) as usize);
        }
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", host.0.id())).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmPeak:"));
    let peak: u64 = peak
        .unwrap()
        .trim()
        .trim_end_matches(" kB")
        .parse()
        .unwrap();
    eprintln!("peak address space {peak} kB");
    assert!(peak * 1024 < sandbox::ADDRESS_SPACE - (32 << 20));
}

/// Runs one attempt in its own copy of this test program, because success is death.
fn run(name: &str) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "attempt", "--ignored", "--nocapture"])
        .env("ATTEMPT", name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
}

/// Running out of memory aborts, which itself needs a forbidden signal.
#[test]
fn system_access_kills_the_process() {
    assert!(run("nothing").success());
    assert!(run("files").success() && run("lookups").success());
    for name in [
        "socket",
        "fork",
        "exec",
        "kill",
        "ioctl",
        "executable memory",
        "make executable",
        "memory",
    ] {
        assert_eq!(run(name).signal(), Some(libc::SIGSYS), "{name}");
    }
}

/// The process that uses the GPU keeps more, but no way to files, others or the network.
#[test]
fn the_gpu_process_keeps_only_its_driver() {
    for name in ["gpu nothing", "gpu files", "gpu refused"] {
        assert!(run(name).success(), "{name}");
    }
    for name in ["gpu socket", "gpu fork", "gpu exec", "gpu kill"] {
        assert_eq!(run(name).signal(), Some(libc::SIGSYS), "{name}");
    }
}

/// It starts without descriptors that weren't meant for it, and can still abort.
#[test]
fn the_gpu_process_keeps_control_of_itself() {
    assert!(run("gpu itself").success());
    assert_eq!(run("gpu abort").signal(), Some(libc::SIGABRT));
}

/// Draws a turned box, and refuses what isn't a scene.
#[test]
#[ignore = "needs a GPU"]
fn a_scene_from_the_script_process_draws_on_the_gpu() {
    let spin = "const ui=require('@rune/ui');module.exports={render(){return ui.col(
        {w:'full',h:224,pad:60,fill:ui.hex('#000000')},
        [ui.box({w:100,h:100,rotate:45,fill:ui.hex('#ffffff')})])}}";
    let mut host = Host::ask(spin, "v 33000");
    let mut gpu = Host::spawn(&gpu_program());
    assert_eq!(gpu.status(), Some(0), "ready");
    assert_eq!(host.status(), Some(2));
    host.bytes(8);
    let length = host.number();
    let scene = host.bytes(length as usize);
    for (whole, rects) in [(1, 1), (0, 0), (1, 1)] {
        gpu.scene(720, 336, whole, &scene);
        assert_eq!(gpu.status(), Some(0));
        assert_eq!(gpu.number(), rects);
        if rects == 0 {
            continue;
        }
        assert_eq!(
            gpu.bytes(16),
            [0, 0, 720, 336].map(u32::to_le_bytes).concat()
        );
        let pixels = gpu.bytes(720 * 336 * 4);
        // The box is 150 pixels wide around (165, 165), turned by 45 degrees.
        let red = |x: usize, y: usize| pixels[(y * 720 + x) * 4];
        assert_eq!([red(165, 165), red(165, 65), red(95, 95)], [255, 255, 0]);
    }
    gpu.scene(720, 336, 0, &scene[..scene.len() / 2]);
    assert_eq!(gpu.status(), Some(1));
    let length = gpu.number();
    gpu.bytes(length as usize);
    gpu.scene(720, 336, 0, &scene);
    assert_eq!(gpu.status(), Some(0), "still draws");
}

/// The picture a GPU makes of a script's first frame.
fn on_the_gpu(source: &str, frame: &str) -> Vec<u8> {
    let mut host = Host::ask(source, frame);
    let mut gpu = Host::spawn(&gpu_program());
    assert_eq!(gpu.status(), Some(0), "ready");
    assert_eq!(host.status(), Some(2), "a scene");
    host.bytes(8);
    let length = host.number();
    let scene = host.bytes(length as usize);
    gpu.scene(720, 336, 1, &scene);
    assert_eq!((gpu.status(), gpu.number()), (Some(0), 1));
    gpu.bytes(16);
    gpu.bytes(720 * 336 * 4)
}

#[test]
#[ignore = "needs a GPU"]
fn drawings_look_the_same_on_both_painters() {
    same_on_both(include_str!("drawing.psychoscript"), "f 33000", "v 33000");
    // In a light theme, which the script only names.
    let colors = "eff1f5e6e9ef4c4f696c6f85bcc0ccdce0e8ccd0da1e66f540a02bdf8e1dd20f398839ef179299";
    let themed = "const ui=require('@rune/ui');module.exports={render(){return ui.col(
        {w:'full',h:224,pad:16,gap:8,fill:'card'},[ui.text('Text in the theme',{size:20}),
        ui.chart({type:'bar',h:120,labels:['a','b'],series:[{values:[3,2]}]})])}}";
    let ask = |frame| format!("c {colors}\n{frame} 33000");
    let picture = same_on_both(themed, &ask("f"), &ask("v"));
    assert_eq!(picture[720 * 4 + 4], [0xe6, 0xe9, 0xef, 255]);
}

/// Draw the first frame with both painters, and return the CPU's.
fn same_on_both(source: &str, cpu: &str, gpu: &str) -> Vec<[u8; 4]> {
    let mut host = Host::ask(source, cpu);
    assert_eq!(host.status(), Some(0));
    host.bytes(8);
    let mut cpu = vec![0; 720 * 336 * 4];
    for _ in 0..host.number() {
        let [x0, y0, x1, y1] = [(); 4].map(|()| host.number() as usize);
        for y in y0..y1 {
            let row = host.bytes((x1 - x0) * 4);
            cpu[(y * 720 + x0) * 4..(y * 720 + x1) * 4].copy_from_slice(&row);
        }
    }
    let gpu = on_the_gpu(source, gpu);
    let pixels = |pixels: &[u8]| pixels.as_chunks::<4>().0.to_vec();
    let far = |(a, b): (&[u8; 4], &[u8; 4])| a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 24);
    let (cpu, gpu) = (pixels(&cpu), pixels(&gpu));
    let lit = cpu.iter().filter(|pixel| pixel[1] > 100).count();
    let different = cpu.iter().zip(&gpu).filter(|pair| far(*pair)).count();
    let any = cpu.iter().zip(&gpu).filter(|(a, b)| a != b).count();
    eprintln!("{lit} bright pixels, {any} differ, {different} visibly");
    assert!(lit > 5000 && different < 250);
    cpu
}

#[test]
#[ignore = "needs a GPU"]
fn a_tilted_box_is_drawn_in_perspective_and_only_by_the_gpu() {
    let source = "const ui=require('@rune/ui');module.exports={render(){return ui.col(
        {w:'full',h:224,center:true,fill:ui.hex('#000000')},[ui.tilt({y:60,distance:300},
        [ui.box({w:200,h:100,fill:ui.hex('#ffffff')})])])}}";
    assert_eq!(Host::start(source).status(), Some(3), "not on the CPU");
    let pixels = on_the_gpu(source, "v 33000");
    let tall = |x: usize| (0..336).filter(|y| pixels[(y * 720 + x) * 4] > 128).count();
    // The left edge comes nearer and the right one goes away.
    let (left, right) = (tall(290), tall(410));
    eprintln!("{left} and {right} pixels tall");
    assert!(right > 60 && left > right + 30);
}

#[test]
#[ignore = "helper for system_access_kills_the_process"]
#[expect(unsafe_code, reason = "makes the raw calls that the sandbox must stop")]
fn attempt() {
    let Ok(name) = std::env::var("ATTEMPT") else {
        return;
    };
    let name = match name.strip_prefix("gpu ") {
        Some(name) => {
            // Without an owner, which would close a number that the sandbox closes too.
            let copy = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
            let inherited = format!("/proc/self/fd/{}", copy.into_raw_fd());
            let is_open = || std::fs::symlink_metadata(&inherited).is_ok();
            assert!(is_open());
            // SAFETY: the test runner owns no descriptor above stderr that it still uses.
            unsafe { sandbox::keep_gpu_files(None, false) }.unwrap();
            assert!(!is_open());
            sandbox::enter_with_gpu().unwrap();
            assert!(std::fs::read_dir("/tmp").is_err());
            assert!(std::fs::read_to_string("/proc/meminfo").is_ok());
            name
        }
        None => {
            // SAFETY: as above.
            unsafe { sandbox::enter() }.unwrap();
            &name
        }
    };
    match name {
        "files" => {
            assert!(std::fs::File::open("/etc/passwd").is_err());
            assert!(std::fs::write("/tmp/bkpr-widget-escape", "x").is_err());
        }
        "lookups" => {
            assert!(std::fs::metadata("/etc").is_err());
            assert!(std::fs::read_link("/proc/self/exe").is_err());
        }
        "refused" => {
            // Nothing here creates or changes anything, even without the filter: then the
            // missing object or file would be the error.
            const KEY: libc::key_t = 0x626b_7072;
            let missing = c"/proc/self/bkpr-missing".as_ptr();
            let answer = |result: i32| (result, std::io::Error::last_os_error().raw_os_error());
            // SAFETY: plain numbers, or strings that live as long as the program.
            let answers = unsafe {
                [
                    answer(libc::shmget(KEY, 0, 0)),
                    answer(libc::msgget(KEY, 0)),
                    answer(libc::semget(KEY, 0, 0)),
                    answer(libc::chmod(missing, 0o600)),
                    answer(libc::chown(missing, u32::MAX, u32::MAX)),
                    answer(libc::utimensat(
                        libc::AT_FDCWD,
                        missing,
                        std::ptr::null(),
                        0,
                    )),
                    answer(libc::removexattr(missing, c"user.bkpr".as_ptr())),
                ]
            };
            assert_eq!(answers, [(-1, Some(libc::EPERM)); 7]);
        }
        "nothing" => std::thread::spawn(|| ()).join().unwrap(),
        "socket" => drop(std::net::TcpStream::connect("127.0.0.1:9")),
        // SAFETY: the sandbox kills this process instead. A child would only exit.
        "fork" => drop(unsafe { libc::fork() }),
        "exec" => drop(Command::new("/bin/true").status()),
        "kill" => drop(test_kill_process(getpid())),
        "itself" => {
            // SAFETY: plain numbers, and signal 0 only asks whether the thread exists.
            let answer =
                unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), libc::gettid(), 0) };
            assert_eq!(answer, 0);
            assert_eq!(getrlimit(Resource::Core).maximum, Some(0));
            assert_eq!(dumpable_behavior().unwrap(), DumpableBehavior::NotDumpable);
            assert_eq!(parent_process_death_signal().unwrap(), Some(Signal::KILL));
        }
        "abort" => std::process::abort(),
        // SAFETY: the byte outlives the call, which the sandbox kills this process for.
        "ioctl" => drop(unsafe { libc::ioctl(0, libc::TIOCSTI, c"x".as_ptr()) }),
        "executable memory" => {
            let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
            // SAFETY: a new private mapping, which nothing uses.
            unsafe { libc::mmap(std::ptr::null_mut(), 4096, prot, flags, -1, 0) };
        }
        "make executable" => {
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
            // SAFETY: a new private mapping, which nothing else uses.
            unsafe {
                let page = libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, flags, -1, 0);
                libc::mprotect(page, 4096, libc::PROT_READ | libc::PROT_EXEC);
            }
        }
        "memory" => drop(std::hint::black_box(vec![
            1u8;
            sandbox::ADDRESS_SPACE as usize
        ])),
        _ => unreachable!(),
    }
    // SAFETY: a plain exit status. The sandbox forbids what a normal exit would do.
    unsafe { libc::_exit(0) }
}

#[test]
fn a_runaway_regular_expression_never_answers_and_dies_when_killed() {
    let mut host =
        Host::start("module.exports={render(){/^(a+)+$/.test('a'.repeat(40)+'b');return null}}");
    let (sender, answer) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let Host(child, _, output) = &mut host;
        scope.spawn(move || sender.send(output.read(&mut [0]).unwrap()));
        std::thread::sleep(Duration::from_secs(1));
        assert!(answer.try_recv().is_err());
        child.kill().unwrap();
        assert_eq!(answer.recv().unwrap(), 0);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    });
}

/// Only a run without input may change the cache, and the next start uses it.
#[test]
#[ignore = "needs a GPU"]
fn the_gpu_cache_is_filled_once_and_only_read_after() {
    let cache = std::env::temp_dir().join(format!("bkpr-widget-cache-{}", std::process::id()));
    std::fs::create_dir(&cache).unwrap();
    let files = || std::fs::read_dir(&cache).unwrap().count();
    let gpu = || {
        let mut command = Command::new(gpu_program());
        command.arg(&cache).env_clear().stderr(Stdio::null());
        command
    };
    let ready = || gpu().stdin(Stdio::null()).output().unwrap().stdout;
    assert_eq!((ready(), files()), (vec![2], 0));
    let filled = gpu().arg("fill").output().unwrap();
    assert!(filled.status.success() && filled.stdout.is_empty());
    assert_eq!(ready(), [0]);
    assert!(files() > 0);
    std::fs::remove_dir_all(&cache).unwrap();
}
